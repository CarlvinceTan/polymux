// @fixture --verify-approval --verify-already-denied
// A successful POST can replay the winner before the transcript has caught up.
const app = await cua.getApp(APP);
await app.waitFor({ role: "button", name: "Allow once", timeout_ms: 10000 });
await app.click({ role: "button", name: "Allow once" });
await app.waitFor({ role: "statictext", name: "Deny", exact: true });
return "ok";
