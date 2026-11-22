import path from "node:path";

const DATA_ROOT_VARIABLE = "JINGCHEN_BASE_DIR";

/**
 * The data root is supplied by the operating-system environment, not by a
 * renderer. An explicit value must be fully qualified: Windows' `\\data`
 * is rooted on the current drive, but is not an absolute Rust Path.
 */
export function resolveDataDirectory(
  explicit: string | undefined,
  fallback: string,
  platform: NodeJS.Platform = process.platform,
): string {
  if (explicit === undefined || explicit.length === 0) return fallback;
  const windowsRoot = platform === "win32" ? path.win32.parse(explicit).root : "";
  const windowsDevicePrefix = platform === "win32" && /^[\\/]{2}[?.][\\/]/.test(explicit);
  const absolute = platform === "win32"
    ? path.win32.isAbsolute(explicit) && windowsRoot.length > 1
      && (!windowsDevicePrefix || /[\\/]$/.test(windowsRoot))
    : path.posix.isAbsolute(explicit);
  if (!absolute || explicit.includes("\0")) {
    throw new Error(`${DATA_ROOT_VARIABLE} 必须是完整的绝对目录路径；请修正环境变量后重新启动。`);
  }
  // Do not resolve against the current directory or silently change the
  // configured path; the Rust sidecar uses this same value for managed data.
  return explicit;
}

/** Preserve APP_DB_PATH independently and remove case-duplicate root keys. */
export function sidecarEnvironment(
  parent: NodeJS.ProcessEnv,
  fallback: string,
  platform: NodeJS.Platform = process.platform,
): NodeJS.ProcessEnv {
  const env = { ...parent };
  const keys = Object.keys(env).filter(key => platform === "win32"
    ? key.toUpperCase() === DATA_ROOT_VARIABLE
    : key === DATA_ROOT_VARIABLE);
  let explicit: string | undefined;
  for (const key of keys) {
    const value = env[key];
    if (value !== undefined && explicit !== undefined && value !== explicit) {
      throw new Error(`${DATA_ROOT_VARIABLE} 存在多个不一致的环境变量；请修正后重新启动。`);
    }
    if (value !== undefined) explicit = value;
    delete env[key];
  }
  env[DATA_ROOT_VARIABLE] = resolveDataDirectory(explicit, fallback, platform);
  return env;
}
