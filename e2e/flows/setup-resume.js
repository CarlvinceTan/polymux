// @fresh
// A forced quit must not roll back a confirmed setup step, including Back.
const app = await cua.getApp(APP);
await app.waitFor({ role: "statictext", name: "Get Started with Polymux", timeout_ms: 10000 });
await app.click({ role: "button", name: "Continue" });
await app.waitFor({ role: "statictext", name: "Choose Where Bots Run" });
// @crash
const app = await cua.getApp(APP);
await app.waitFor({ role: "statictext", name: "Choose Where Bots Run" });
await app.click({ role: "button", name: "Continue" });
await app.waitFor({ role: "statictext", name: "Connect a Model" });
// @crash
const app = await cua.getApp(APP);
await app.waitFor({ role: "statictext", name: "Connect a Model" });
await app.click({ role: "button", name: "Back" });
await app.waitFor({ role: "statictext", name: "Choose Where Bots Run" });
// @crash
const app = await cua.getApp(APP);
await app.waitFor({ role: "statictext", name: "Choose Where Bots Run" });
await app.click({ role: "button", name: "Back" });
await app.click({ role: "button", name: "Skip for now" });
const assistant = { role: "button", name: "Assistant, " };
await app.waitFor({ ...assistant, timeout_ms: 10000 });
if ((await app.query(assistant)).length !== 1) throw new Error("Setup duplicated the default Assistant");
return "ok";
