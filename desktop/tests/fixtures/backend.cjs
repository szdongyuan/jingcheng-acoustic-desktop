const readline = require("node:readline");
const fs = require("node:fs");

const send = (value) => process.stdout.write(`${JSON.stringify(value)}\n`);
readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const request = JSON.parse(line);
  switch (request.method) {
    case "echo": {
      const bytes = Buffer.from(`${JSON.stringify({ event: "progress", data: { text: "录音" } })}\n`);
      const split = bytes.indexOf(Buffer.from("录")) + 1;
      process.stdout.write(bytes.subarray(0, split));
      process.stdout.write(bytes.subarray(split));
      send({ id: request.id, result: request.params });
      break;
    }
    case "error":
      send({ id: request.id, error: { code: "BAD_VALUE", message: "输入错误" } });
      break;
    case "delay":
      setTimeout(() => send({ id: request.id, result: "late" }), 100);
      break;
    case "crash":
      process.exit(7);
      break;
    case "invalid":
      process.stdout.write("not-json\n");
      break;
    case "config.export":
    case "records.export":
      // Simulate a protocol failure while a worker is still publishing.
      process.stdout.write("not-json\n");
      setTimeout(() => fs.writeFileSync(request.params.target_path, "late package"), 100);
      break;
    case "system.shutdown":
      switch (process.argv[2]) {
        case "crash_after_ack":
          process.stdout.write(`${JSON.stringify({ id: request.id, result: { ok: true } })}\n`, () => process.exit(7));
          break;
        case "exit_without_ack":
          process.exit(0);
          break;
        case "hang_after_ack":
          send({ id: request.id, result: { ok: true } });
          break;
        case "corrupt_after_ack":
          process.stdout.write(`${JSON.stringify({ id: request.id, result: { ok: true } })}\nnot-json\n`, () => process.exit(0));
          break;
        case "decline_shutdown":
          send({ id: request.id, result: { ok: false } });
          break;
        default:
          send({ id: request.id, result: { ok: true } });
          setTimeout(() => process.exit(0), 20);
      }
      break;
  }
});
