// @fixture --verify-fixture --verify-profile --verify-profile-media --verify-media-slow
// A second download may finish, but it must not undo closing the shared Quick Look panel.
const app = await cua.getApp(APP);
const chief = await app.waitFor({ role: "button", name: "Chief, ", timeout_ms: 10000 });
await app.click(chief.element_token);
const photo = { role: "button", name: "View Outgoing.png" };
const video = { role: "button", name: "View Outgoing.mp4" };
const panel = async () => (await cua.listWindows()).find(w => w.class.includes("QLPreview"));
async function download(item) {
  await app.click(item);
  for (let i = 0; i < 20; i++) {
    const [progress] = await app.query({ name: item.name });
    if (progress?.role === "AXBusyIndicator" || progress?.value === "Loading") return;
    await cua.sleep(100);
  }
  throw new Error(`Did not observe a pending download for ${item.name}`);
}
async function finished(item) {
  await app.waitFor({ ...item, timeout_ms: 15000 });
  await app.waitFor({ ...item, value: "Loading", gone: true, timeout_ms: 15000 });
}
async function viewer(name) {
  for (let i = 0; i < 50; i++) {
    const window = await panel();
    if (window) {
      const preview = await cua.getApp({ pid: window.pid, windowId: window.number });
      await preview.waitFor({ text: name });
      return preview;
    }
    await cua.sleep(100);
  }
  throw new Error(`Quick Look did not open ${name}`);
}
async function dismiss(preview) {
  await preview.click({ role: "button", name: "Close", exact: true, windowOnly: true });
  for (let i = 0; i < 40; i++) {
    if (!(await panel())) return;
    await cua.sleep(50);
  }
  throw new Error("Quick Look did not close");
}
await app.waitFor(photo);
await download(photo);
await finished(photo);
const first = await viewer("Outgoing.png");
await download(video);
await dismiss(first);
await finished(video);
for (let i = 0; i < 10; i++) {
  if (await panel()) throw new Error("The second download reopened Quick Look");
  await cua.sleep(100);
}
// An explicit request still opens the cached file.
await app.click(video);
await dismiss(await viewer("Outgoing.mp4"));
return "ok";
