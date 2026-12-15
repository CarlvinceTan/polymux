// @fresh
// Setup connects Ollama on the page; when it isn't reachable (this flow needs nothing on port 11434), nothing is left behind.
let app = await cua.getApp(APP);
for (let i = 0; i < 80 && !(await app.query({ role: "statictext", name: "Get Started with Polymux" })).length; i++) await cua.sleep(250);
await app.click({ role: "button", name: "Continue" });
await app.click({ role: "button", name: "Continue" });
await app.click({ role: "button", name: "Add a provider" });
// Popular providers come first; one with several ways to connect asks which.
for (const name of ["OpenAI", "Anthropic", "Google Gemini", "OpenRouter"]) await app.waitFor({ role: "button", name, timeout_ms: 10000 });
await app.click({ role: "button", name: "OpenAI" });
await app.waitFor({ role: "button", name: "OpenAI · OpenAI (ChatGPT subscription)", timeout_ms: 5000 });
await app.waitFor({ role: "button", name: "OpenAI · OpenAI API key", timeout_ms: 5000 });
await app.click({ role: "button", name: "Back" });
await app.click({ role: "button", name: "Other providers" });
await app.typeText("olla", { role: "textfield", name: "Search providers" });
await app.click({ role: "button", name: "Ollama · Models on this computer" });
await app.waitFor({ role: "textfield", name: "Base URL", timeout_ms: 5000 });
await app.click({ role: "button", name: "Connect" });
for (let i = 0; i < 60 && !(await app.query({ text: "Couldn’t reach Ollama. Open it on this computer, then connect again." })).length; i++) await cua.sleep(250);
await app.waitFor({ text: "Couldn’t reach Ollama. Open it on this computer, then connect again.", timeout_ms: 1000 });
for (let i = 0; i < 3; i++) await app.click({ role: "button", name: "Back" });
await app.waitFor({ role: "button", name: "Set up a model later", timeout_ms: 5000 });
await cua.sleep(2500);
if ((await app.query({ text: "Ollama" })).length) throw new Error("A failed Ollama connection stayed");
await app.waitFor({ role: "button", name: "Add a provider", timeout_ms: 1000 });

// Finish discovery after Back. The connection can succeed, but cannot pop the search page.
const { createServer } = await import("node:http");
let discovery;
const endpoint = createServer((request, response) => {
    if (request.url === "/v1/models") discovery = response;
    else response.writeHead(404).end();
});
await new Promise(resolve => endpoint.listen(0, "127.0.0.1", resolve));
try {
    await app.click({ role: "button", name: "Add a provider" });
    await app.click({ role: "button", name: "Other providers" });
    await app.click({ role: "button", name: "Ollama · Models on this computer" });
    const field = { role: "textfield", name: "Base URL" };
    await app.setValue(field, "");
    await app.typeText(`http://127.0.0.1:${endpoint.address().port}/v1`, field);
    await app.click({ role: "button", name: "Connect" });
    for (let i = 0; i < 100 && !discovery; i++) await cua.sleep(50);
    if (!discovery) throw new Error("Ollama discovery never started");
    await app.click({ role: "button", name: "Back" });
    const search = { role: "textfield", name: "Search providers" };
    await app.waitFor(search);
    discovery.end(JSON.stringify({ data: [{ id: "alpha" }] }));
    await cua.sleep(1000);
    await app.waitFor({ ...search, timeout_ms: 1000 });
    for (let i = 0; i < 2; i++) await app.click({ role: "button", name: "Back" });
    await app.waitFor({ role: "button", name: "Add another provider", timeout_ms: 5000 });
} finally {
    endpoint.close();
    endpoint.closeAllConnections();
}
return "ok";
