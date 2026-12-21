// @fresh
// @second-server
// Joining a network from a new install leaves no extra server behind.
const app = await cua.getApp(APP);
// A new install opens with the welcome once its server is up; this flow starts past it.
for (let i = 0; i < 80; i++) {
  if ((await app.query({ role: "button", name: "Skip for now" })).length) {
    await app.click({ role: "button", name: "Skip for now" });
    break;
  }
  await cua.sleep(250);
}
await app.waitFor({ role: "button", name: "Settings", timeout_ms: 10000 });
// The new server holds only its untouched default bot, which joining doesn't count as chats.
await app.waitFor({ role: "button", name: "Assistant", timeout_ms: 10000 });
await app.click({ role: "button", name: "Settings" });
await app.click({ role: "button", name: "Network" });
await app.waitFor({ role: "checkbox", name: "Run a server here", timeout_ms: 10000 });
await app.click({ role: "button", name: "Join network" });
await app.waitFor({ role: "textfield", name: "Pairing link", timeout_ms: 10000 });
await app.typeText(SECOND_LINK, { role: "textfield", name: "Pairing link" });
await app.pressKey("return", { role: "textfield", name: "Pairing link" });

await app.waitFor({ role: "button", name: "Settings", timeout_ms: 10000 });
for (let i = 0; i < 40; i++) {
  await cua.sleep(250);
  const entries = (await app.query({ role: "button" })).filter((item) => item.label?.startsWith("Chats on "));
  if (!entries.length && i > 8) break;
  if (i === 39) throw new Error("The empty server stayed");
}
await app.click({ role: "button", name: "Settings" });
await app.click({ role: "button", name: "Network" });
// Stopping waits out the server's grace for the open chat's stream, then closes Settings.
for (let i = 0; ; i++) {
  const [toggle] = await app.query({ role: "checkbox", name: "Run a server here" });
  if (toggle && !["1", "true"].includes(String(toggle.value))) break;
  if (i === 40) throw new Error("This Mac's server is still running");
  if (!toggle && (await app.query({ role: "button", name: "Settings" })).length) {
    await app.click({ role: "button", name: "Settings" });
    await app.click({ role: "button", name: "Network" });
  }
  await cua.sleep(250);
}
await app.pressKey("escape");
return "ok";
