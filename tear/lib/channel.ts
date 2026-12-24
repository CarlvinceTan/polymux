// A client of the app's DEBUG channel: newline-delimited JSON, one request at a time. macOS: the
// instance's unix socket. Touch: a loopback TCP listener the app dials (E2EDial.swift), with a token.
import net from "node:net";
import { randomBytes } from "node:crypto";

export type Reply = Record<string, any> & { ok: boolean; activated?: boolean; error?: string };

export class Channel {
  private socket!: net.Socket;
  private buffer = "";
  private waiting: { resolve: (r: Reply) => void; reject: (e: Error) => void }[] = [];
  /** Counts replies that reported the app taking focus; the sweep fails on any. */
  activations = 0;

  private attach(socket: net.Socket) {
    this.socket = socket;
    socket.setEncoding("utf8");
    socket.on("data", chunk => {
      this.buffer += chunk;
      for (let i; (i = this.buffer.indexOf("\n")) >= 0;) {
        const line = this.buffer.slice(0, i);
        this.buffer = this.buffer.slice(i + 1);
        this.waiting.shift()?.resolve(JSON.parse(line));
      }
    });
    socket.on("close", () => this.waiting.splice(0).forEach(w => w.reject(new Error("app closed the channel"))));
  }

  /** macOS: connect to the unix socket, retrying while the app starts. */
  static async unix(path: string, timeoutMs = 60_000): Promise<Channel> {
    const c = new Channel();
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      try {
        await new Promise<void>((ok, bad) => {
          const s = net.createConnection(path);
          s.once("connect", () => { c.attach(s); ok(); });
          s.once("error", bad);
        });
        return c;
      } catch (e) {
        if (Date.now() > deadline) throw new Error(`no channel at ${path}: ${e}`);
        await new Promise(r => setTimeout(r, 100));
      }
    }
  }

  /** iOS: listen on loopback; the app dials in with the token. Returns the address to give the app. */
  static listen(): Promise<{ address: string; token: string; accepted: (timeoutMs?: number) => Promise<Channel> }> {
    const token = randomBytes(16).toString("hex");
    return new Promise(resolve => {
      const server = net.createServer();
      let pending!: (c: Channel) => void;
      const got = new Promise<Channel>(r => (pending = r));
      server.on("connection", s => {
        s.setNoDelay(true);
        s.setEncoding("utf8");
        s.once("data", line => {
          let hello: any;
          try { hello = JSON.parse(String(line).split("\n")[0]); } catch { return s.destroy(); }
          if (hello.token !== token) return s.destroy();
          const c = new Channel();
          c.attach(s);
          server.close();
          pending(c);
        });
      });
      server.listen(0, "127.0.0.1", () => {
        const { port } = server.address() as net.AddressInfo;
        resolve({ address: `127.0.0.1:${port}`, token, accepted: (t = 30_000) =>
          Promise.race([got, new Promise<Channel>((_, bad) => setTimeout(() => bad(new Error("the app never dialed in")), t))]) });
      });
    });
  }

  async call(cmd: string, args: Record<string, unknown> = {}, timeoutMs = 20_000): Promise<Reply> {
    const reply = await new Promise<Reply>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`channel ${cmd} timed out`)), timeoutMs);
      this.waiting.push({ resolve: r => { clearTimeout(timer); resolve(r); }, reject });
      this.socket.write(JSON.stringify({ cmd, ...args }) + "\n");
    });
    if (reply.activated) this.activations++;
    if (!reply.ok) throw new Error(`channel ${cmd}: ${reply.error}`);
    return reply;
  }

  close() { this.socket?.destroy(); }
}
