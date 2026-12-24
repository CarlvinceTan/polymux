// @fixture --verify-fixture --verify-plugins --verify-providers
// Switcher badges sit on the icon's corner and can be turned off, leaving the chat rows' counts alone.
const app = await cua.getApp(APP);
async function count(shown) {
  for (let attempt = 0; attempt < 60; attempt++) {
    const [chats] = await app.query({ role: "button", name: "Chats", exact: true });
    if (chats && Boolean(chats.value) === shown) return;
    await cua.sleep(150);
  }
  throw new Error(shown ? "The Chats count is missing with Board open" : "Badges stayed on");
}
async function toggle() {
  await app.click({ role: "button", name: "Settings" });
  await app.click({ role: "checkbox", name: "Switcher badges" });
  await app.click({ role: "button", name: "Close Settings" });
}
await app.click({ role: "button", name: "Board" });
await count(true);
await toggle();
await count(false);
await app.click({ role: "button", name: "Chats", exact: true });
let aria;
for (let attempt = 0; attempt < 40 && !aria?.value?.includes("Unread"); attempt++) {
  aria = (await app.query({ role: "button", name: "Aria" })).find((row) => row.label.startsWith("Aria, "));
  if (!aria?.value?.includes("Unread")) await cua.sleep(150);
}
if (!aria?.value?.includes("Unread")) throw new Error("Turning badges off cleared a chat row's count");
await toggle();
await count(true);
return "ok";
