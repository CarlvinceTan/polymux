// @fixture --verify-fixture --verify-plugins --verify-call-ready
// Arrange's previews can be tried: the switcher and buttons respond in place without leaving Settings.
const app = await cua.getApp(APP);
await app.waitFor({ role: "button", name: "Settings", timeout_ms: 10000 });
await app.click({ role: "button", name: "Settings" });
await app.click({ role: "button", name: "Plugins" });
await app.click({ role: "button", name: "Arrange plugins" });
await app.waitFor({ role: "button", name: "Board", timeout_ms: 5000 });
await app.click({ role: "button", name: "Board" });
await app.click({ role: "button", name: "Drive" });
await app.click({ role: "button", name: "Speech conversation" });
await app.waitFor({ role: "heading", name: "Arrange", timeout_ms: 3000 });
await app.click({ role: "button", name: "Move Drive up" });
await app.waitFor({ role: "button", name: "Drive", timeout_ms: 3000 });
await app.click({ role: "button", name: "Close Settings" });
return "ok";
