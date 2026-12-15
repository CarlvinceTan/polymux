// @fixture --verify-approval --verify-answer-race
// While our requests are held, another device answers both cards via the transcript.
const app = await cua.getApp(APP);
const answer = name => ({ role: "statictext", name, exact: true });
await app.waitFor({ role: "button", name: "Allow once", timeout_ms: 10000 });
await app.click({ role: "button", name: "Allow once" });
await app.click({ role: "button", name: "A. Plan my day" });
await app.waitFor(answer("Allow once"));
await app.waitFor(answer("Plan my day"));
await app.click({ role: "button", name: "Answer elsewhere" });
await app.waitFor(answer("Deny"));
await app.waitFor(answer("Build something"));
await app.click({ role: "button", name: "Fail answer" });
await app.waitFor(answer("Deny"));
await app.waitFor(answer("Build something"));
if ((await app.query({ text: "Couldn’t record" })).length) throw new Error("Already answered cards show a failure");
if ((await app.query(answer("Allow once"))).length) throw new Error("The losing choice is still visible");
return "ok";
