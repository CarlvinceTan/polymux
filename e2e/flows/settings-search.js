// Settings search lists matching tabs and sections, opens the picked one, and clearing brings the tabs back.
const app = await cua.getApp(APP);
const field = { role: "textfield", name: "Search settings" };
const clear = { role: "button", name: "Clear settings search" };
await app.click({ role: "button", name: "Settings" });
await app.waitFor({ ...field, timeout_ms: 5000 });
await app.typeText("voice", field);
await app.waitFor({ role: "button", name: "Voice", timeout_ms: 5000 });
for (const name of ["Network", "Vault", "Plugins"]) {
    if ((await app.query({ role: "button", name })).length) throw new Error("Search kept the " + name + " tab");
}
await app.click({ role: "button", name: "Voice" });
await app.waitFor({ role: "button", name: "Voice provider", timeout_ms: 5000 });
await app.waitFor({ role: "button", name: "Dictation language", timeout_ms: 5000 });
// A row label finds its section.
await app.click(clear);
await app.typeText("theme", field);
await app.waitFor({ role: "button", name: "Appearance, General", timeout_ms: 5000 });
// Updates now belongs to the Server section of Versions.
await app.click(clear);
await app.typeText("updates", field);
await app.waitFor({ role: "button", name: "Server, Versions", timeout_ms: 5000 });
await app.click(clear);
await app.typeText("zzq", field);
await app.waitFor({ text: "No results.", timeout_ms: 5000 });
await app.click(clear);
await app.waitFor({ role: "button", name: "Plugins", timeout_ms: 5000 });
const [voice] = await app.query({ role: "button", name: "Voice", exact: true });
if (!voice?.selected) throw new Error("Clearing search left Voice unselected");
await app.click({ role: "button", name: "Close Settings" });
return "ok";
