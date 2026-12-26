// Run by `python3 e2e/imessage.py --ui`, against a throwaway app and server whose Marketplace holds the iMessage
// package pointed at a fake Messages. The plugin's own page links a phone: pick a bot, see the code and its expiry.
let app = await cua.getApp(APP);
const bot = "Pager bot";
await app.click({ role: "button", name: "New chat" });
app = await pick(app, "New Bot");
await app.waitFor({ role: "textfield", name: "Name" });
await app.typeText(bot, { role: "textfield", name: "Name" });
await app.click({ role: "button", name: "Create" });
await app.waitFor({ role: "button", name: "Close New Bot", gone: true });

await app.click({ role: "button", name: "Settings" });
await app.click({ role: "button", name: "Plugins" });
await app.click({ role: "button", name: "Marketplace" });
await app.click({ role: "button", name: "Install iMessage" });
await app.click({ role: "button", name: "Install" });
await app.waitFor({ text: "Installed" });
await app.click({ role: "button", name: "Installed" });
await app.click({ role: "button", name: "iMessage" });
await app.click({ role: "checkbox", name: bot });
await app.waitFor({ role: "checkbox", name: bot, value: "1" });
await app.click({ role: "button", name: "Close Settings" });

let rows = [];
for (let i = 0; i < 60 && !rows.length; i++) {
  rows = (await app.query({ role: "button", name: bot })).filter((item) => item.label.startsWith(`${bot}, `));
  if (!rows.length) await cua.sleep(500);
}
if (!rows.length) throw new Error(`${bot} row is missing`);
await app.click(rows[0].element_token);
await app.click({ role: "button", name: "iMessage" });
await app.waitFor({ text: "Link a phone", timeout_ms: 15000 });
await app.waitFor({ text: "No linked phones." });
await app.waitFor({ text: "200 a day" });
await app.click({ role: "button", name: "Link" });
await app.waitFor({ text: "Expires in", timeout_ms: 10000 });
const code = /^[A-Z2-9]{8}$/;
const found = (await app.query({})).flatMap((item) => [item.label, item.value]).find((text) => code.test((text || "").trim()));
if (!found) throw new Error("No pairing code shown");
const shown = found.trim();
await app.click({ role: "button", name: "Close side panel" });
return `The iMessage page made code ${shown} for ${bot}`;
