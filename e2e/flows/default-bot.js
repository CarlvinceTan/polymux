// @fresh
// A new user starts in a chat with the default bot; once deleted, it stays gone.
let app = await cua.getApp(APP);
// A new install opens with the welcome once its server is up; this flow starts past it.
for (let i = 0; i < 80; i++) {
  if ((await app.query({ role: "button", name: "Skip for now" })).length) {
    await app.click({ role: "button", name: "Skip for now" });
    break;
  }
  await cua.sleep(250);
}
await app.waitFor({ role: "button", name: "Assistant", timeout_ms: 15000 });
// Its chat is open, ready for a first message.
await app.waitFor({ role: "button", name: "Edit Assistant’s profile", timeout_ms: 10000 });
await app.waitFor({ role: "textfield", name: "Message", timeout_ms: 10000 });
await app.openMenu({ role: "button", name: "Assistant" });
await app.click({ role: "menuitem", name: "Delete" });
await app.click({ role: "button", name: "Delete" });
await app.waitFor({ role: "button", name: "Assistant", gone: true, timeout_ms: 10000 });
await app.waitFor({ role: "button", name: "New Bot", timeout_ms: 10000 });
return "ok";
// @relaunch
let app;
for (let i = 0; i < 40; i++) {
  try { app = await cua.getApp(APP); break; } catch { await cua.sleep(250); }
}
await app.waitFor({ role: "button", name: "New Bot", timeout_ms: 15000 });
if ((await app.query({ role: "button", name: "Assistant" })).length) throw new Error("The deleted default bot came back");
return "ok";
