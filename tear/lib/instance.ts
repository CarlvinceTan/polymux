// One isolated "Polymux N" instance per host process: scripts/run.sh with the shared prebuilt app and server,
// its own data, preferences and port. Killed by PID on exit; run.sh deletes its data then.
import { spawn, type ChildProcess } from "node:child_process";
import { existsSync } from "node:fs";
import path from "node:path";

const root = path.resolve(import.meta.dir, "../..");
export interface Instance { name: string; data: string; sock: string; stop(): void; pid: number }
let current: Promise<Instance> | undefined;

export function instance(): Promise<Instance> {
  return (current ??= start());
}

async function start(): Promise<Instance> {
  const app = process.env.POLYMUX_E2E_APP ?? path.join(root, ".build/e2e-app/Polymux.app");
  if (!existsSync(app) || !existsSync(path.join(root, ".build/e2e-server"))) throw new Error("build the shared app and server first (tear/coverage.md)");
  const env = { ...process.env, POLYMUX_E2E: "1", POLYMUX_E2E_PREBUILT: "1", POLYMUX_E2E_APP: app };
  const child: ChildProcess = spawn(path.join(root, "scripts/run.sh"), ["--no-watch"], { cwd: root, env, stdio: ["ignore", "pipe", "inherit"], detached: true });
  const stop = () => { try { process.kill(child.pid!, "SIGTERM"); } catch {} };
  // Tear may kill this host without running exit handlers; stop the instance when this process goes.
  spawn("/bin/sh", ["-c", `while kill -0 ${process.pid} 2>/dev/null; do sleep 1; done; kill -TERM ${child.pid}`],
    { stdio: "ignore", detached: true }).unref();
  process.on("exit", stop);
  for (const s of ["SIGINT", "SIGTERM"] as const) process.on(s, () => { stop(); process.exit(1); });
  let out = "";
  const data = await new Promise<string>((resolve, reject) => {
    child.on("exit", c => reject(new Error(`run.sh exited ${c}:\n${out}`)));
    child.stdout!.on("data", d => {
      out += d;
      const m = out.match(/^ {2}data: *(.*)$/m);
      if (m && out.includes("Press Ctrl-C")) resolve(m[1]);
    });
  });
  const name = out.match(/^(Polymux \d+) running/m)![1];
  return { name, data, sock: path.join(path.dirname(data), "e2e.sock"), stop, pid: child.pid! };
}
