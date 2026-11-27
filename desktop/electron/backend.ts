import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { isShutdownConfirmed } from "./shutdown";

export type BackendEvent = { event: string; data: unknown };

export class BackendError extends Error {
  constructor(public readonly code: string, message: string, public readonly requestMayHaveBeenSent = false) {
    super(message);
    this.name = "BackendError";
  }
}

type Pending = {
  resolve: (result: unknown) => void;
  reject: (error: BackendError) => void;
  timer: NodeJS.Timeout;
};

type Options = {
  executable: string;
  args?: string[];
  env?: NodeJS.ProcessEnv;
  timeoutMs?: number;
  onEvent?: (event: BackendEvent) => void;
};

const MAX_LINE_BYTES = 16 * 1024 * 1024;
const MAX_REQUEST_BYTES = 1024 * 1024;
const MAX_PENDING = 128;

/** A single backend process using newline-delimited JSON. Audio never passes through this transport. */
export class RustBackend {
  private readonly child: ChildProcessWithoutNullStreams;
  private readonly pending = new Map<number, Pending>();
  // RPC ownership outlives the caller's timeout.
  private readonly layoutSettlements = new Map<number, number>();
  private readonly timeoutMs: number;
  private readonly onEvent: (event: BackendEvent) => void;
  private readonly closed: Promise<{ code: number | null; signal: NodeJS.Signals | null }>;
  private nextId = 1;
  private buffer = Buffer.alloc(0);
  private state: "starting" | "running" | "failed" | "stopped" = "starting";
  private failureMessage = "后端尚未启动";
  private stderrTail = "";
  private shuttingDown = false;

  constructor(options: Options) {
    this.timeoutMs = options.timeoutMs ?? 60_000;
    this.onEvent = options.onEvent ?? (() => {});
    this.child = spawn(options.executable, options.args ?? [], {
      windowsHide: true,
      stdio: ["pipe", "pipe", "pipe"],
      env: options.env ?? process.env,
    });
    this.child.once("spawn", () => {
      if (this.state === "starting") this.state = "running";
    });
    this.child.stdout.on("data", (chunk: Buffer) => this.receive(chunk));
    this.child.stderr.on("data", (chunk: Buffer) => {
      this.stderrTail = (this.stderrTail + chunk.toString("utf8")).slice(-16_384);
    });
    this.child.stdin.on("error", (error) => this.fail(`后端输入连接失败：${error.message}`));
    this.child.once("error", (error) => this.fail(`无法启动后端：${error.message}`));
    // `exit` may precede delivery of the final stdout bytes. `close` follows
    // stream drainage, so a flushed shutdown confirmation cannot be lost.
    this.closed = new Promise((resolve) => this.child.once("close", (code, signal) => {
      if (this.state !== "stopped") {
        if (this.shuttingDown && code === 0 && signal === null && this.state !== "failed") {
          this.state = "stopped";
          this.failureMessage = "后端已正常退出";
          // A zero exit code alone is not a shutdown acknowledgement.
          this.rejectPending(new BackendError("BACKEND_STOPPED", "后端退出前未完成请求", true));
        } else {
          const detail = this.stderrTail.trim().slice(-2_000);
          this.fail(`后端已退出（代码 ${code ?? "无"}，信号 ${signal ?? "无"}）${detail ? `：${detail}` : ""}`);
        }
      }
      resolve({ code, signal });
    }));
  }

  invoke(method: string, params: unknown = {}, timeoutMs = this.timeoutMs, settlementToken?: number): Promise<unknown> {
    // During clean exit stdin can close before the shutdown reply drains.
    if (this.shuttingDown && method !== "system.shutdown") {
      return Promise.reject(new BackendError("SHUTTING_DOWN", "后端正在安全关闭"));
    }
    if (!this.child.stdin.writable) this.fail("后端输入连接已关闭");
    if (this.state === "failed" || this.state === "stopped") {
      return Promise.reject(new BackendError("BACKEND_UNAVAILABLE", this.failureMessage));
    }
    if (typeof method !== "string" || !/^[a-zA-Z][a-zA-Z0-9_.-]{0,127}$/.test(method)) {
      return Promise.reject(new BackendError("INVALID_REQUEST", "无效的后端方法名称"));
    }
    if (settlementToken !== undefined && (method !== "test.dashboard_layout"
      || !Number.isSafeInteger(settlementToken) || settlementToken <= 0)) {
      return Promise.reject(new BackendError("INVALID_REQUEST", "无效的布局读取请求令牌"));
    }
    if (!Number.isFinite(timeoutMs) || timeoutMs <= 0) {
      return Promise.reject(new BackendError("INVALID_REQUEST", "请求超时必须大于零"));
    }
    if (this.pending.size >= MAX_PENDING && method !== "system.shutdown") {
      return Promise.reject(new BackendError("BACKEND_BUSY", "后端请求过多，请稍后重试"));
    }
    const id = this.nextId++;
    let line: string;
    try {
      line = JSON.stringify({ id, method, params }) + "\n";
    } catch {
      return Promise.reject(new BackendError("INVALID_REQUEST", "请求参数无法序列化"));
    }
    if (Buffer.byteLength(line) > MAX_REQUEST_BYTES) {
      return Promise.reject(new BackendError("INVALID_REQUEST", "请求参数过大"));
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new BackendError("TIMEOUT", `后端请求 ${method} 超时，操作可能仍在执行，请先查询状态`, true));
      }, timeoutMs);
      this.pending.set(id, { resolve, reject, timer });
      if (settlementToken !== undefined) this.layoutSettlements.set(id, settlementToken);
      this.child.stdin.write(line, (error) => {
        if (error) this.fail(`后端请求发送失败：${error.message}`);
      });
    });
  }

  /** Wait for both the explicit save acknowledgement and a clean process exit. */
  async shutdown(timeoutMs = 30_000): Promise<void> {
    if (this.shuttingDown) throw new BackendError("SHUTTING_DOWN", "后端正在安全关闭");
    this.shuttingDown = true;
    const started = performance.now();
    try {
      const result = await this.invoke("system.shutdown", {}, timeoutMs);
      if (!isShutdownConfirmed(result)) {
        throw new BackendError("SHUTDOWN_UNCONFIRMED", "后端未确认录音已安全保存");
      }
      const remaining = timeoutMs - (performance.now() - started);
      if (remaining <= 0) throw new BackendError("TIMEOUT", "后端关闭超时，无法确认进程已安全退出");
      const outcome = await new Promise<{ code: number | null; signal: NodeJS.Signals | null }>((resolve, reject) => {
        const timer = setTimeout(() => reject(new BackendError("TIMEOUT", "后端关闭超时，无法确认进程已安全退出")), remaining);
        this.closed.then((value) => { clearTimeout(timer); resolve(value); });
      });
      if (this.state === "failed") {
        throw new BackendError("SHUTDOWN_FAILED", `后端关闭期间通信失败：${this.failureMessage}`);
      }
      if (outcome.code !== 0 || outcome.signal !== null) {
        throw new BackendError("SHUTDOWN_FAILED", `后端异常退出（代码 ${outcome.code ?? "无"}，信号 ${outcome.signal ?? "无"}），无法确认录音完整性`);
      }
    } finally {
      this.shuttingDown = false;
    }
  }

  /** Only call after the backend has confirmed a safe shutdown, or the user forced it. */
  stop(): void {
    if (this.state === "stopped") return;
    const wasFailed = this.state === "failed";
    this.state = "stopped";
    this.failureMessage = "后端已停止";
    if (!wasFailed) this.rejectPending(new BackendError("BACKEND_STOPPED", this.failureMessage, true));
    this.child.stdin.end();
    if (!this.child.killed) this.child.kill();
  }

  private receive(chunk: Buffer): void {
    if (this.state === "failed" || this.state === "stopped") return;
    this.buffer = Buffer.concat([this.buffer, chunk]);
    for (;;) {
      const newline = this.buffer.indexOf(10);
      if (newline < 0) {
        if (this.buffer.length > MAX_LINE_BYTES) this.protocolFailure("响应过大");
        return;
      }
      if (newline > MAX_LINE_BYTES) {
        this.protocolFailure("响应过大");
        return;
      }
      const line = this.buffer.subarray(0, newline).toString("utf8").trim();
      this.buffer = this.buffer.subarray(newline + 1);
      if (!line) continue;
      let message: unknown;
      try {
        message = JSON.parse(line);
      } catch {
        this.protocolFailure("响应不是有效的 JSON");
        return;
      }
      if (!message || typeof message !== "object" || Array.isArray(message)) {
        this.protocolFailure("响应格式无效");
        return;
      }
      const record = message as Record<string, unknown>;
      if (typeof record.event === "string" && "data" in record) {
        this.emit({ event: record.event, data: record.data });
        continue;
      }
      if (typeof record.id !== "number" || (!Object.hasOwn(record, "result") && !Object.hasOwn(record, "error"))) {
        this.protocolFailure("响应缺少请求 ID 或结果");
        return;
      }
      this.settleLayout(record.id);
      const pending = this.pending.get(record.id);
      // Responses may legitimately arrive after a timeout; never attach one to a new request.
      if (!pending) continue;
      this.pending.delete(record.id);
      clearTimeout(pending.timer);
      if (Object.hasOwn(record, "error")) {
        const error = record.error as Record<string, unknown> | null;
        pending.reject(new BackendError(
          typeof error?.code === "string" ? error.code : "BACKEND_ERROR",
          typeof error?.message === "string" ? error.message : "后端请求失败",
        ));
      } else {
        pending.resolve(record.result);
      }
    }
  }

  private protocolFailure(message: string): void {
    this.fail(`后端通信协议错误：${message}`);
    // Communication failure is not evidence that capture is idle. Leave the
    // sidecar alive until shutdown has been confirmed or the user forces exit.
  }

  private fail(message: string): void {
    if (this.state === "failed" || this.state === "stopped") return;
    this.state = "failed";
    this.failureMessage = message;
    this.rejectPending(new BackendError("BACKEND_UNAVAILABLE", message, true));
  }

  private emit(event: BackendEvent): void {
    try { this.onEvent(event); } catch { /* renderer cannot break IPC */ }
  }

  private settleLayout(id: number): void {
    const token = this.layoutSettlements.get(id);
    if (token === undefined) return;
    this.layoutSettlements.delete(id);
    this.emit({ event: "dashboard_layout_settled", data: { id, token } });
  }

  private rejectPending(error: BackendError): void {
    // Deliver disconnect first so a timed-out renderer does not mistake the
    // following settlement for a late reply it should retry.
    this.emit({ event: "backend.disconnected", data: { message: error.message } });
    for (const id of this.layoutSettlements.keys()) this.settleLayout(id);
    for (const request of this.pending.values()) {
      clearTimeout(request.timer);
      request.reject(error);
    }
    this.pending.clear();
  }
}
