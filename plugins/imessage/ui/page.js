"use strict";

const $ = (id) => document.getElementById(id);
const chat = new URLSearchParams(location.search).get("chat") || (window.polymux && window.polymux.chat) || "";
let expiry = 0;
let ticker = 0;

async function call(path, body) {
  const options = body === undefined
    ? { cache: "no-store" }
    : { method: "POST", cache: "no-store", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
  const response = await fetch(path, options);
  if (!response.ok) throw new Error(String(response.status));
  return response.status === 204 ? null : response.json();
}

// A failed action shows one quiet line beside it, which clears on the next success.
function quiet(id, text) {
  $(id).textContent = text || "";
  $(id).hidden = !text;
}

function renderBots(bots) {
  const select = $("bot");
  const chosen = select.value || chat;
  select.replaceChildren(...bots.map((bot) => new Option(bot.name || bot.id, bot.id)));
  if (bots.some((bot) => bot.id === chosen)) select.value = chosen;
  $("make").disabled = !bots.length;
}

function renderLinks(links) {
  const list = $("links");
  list.replaceChildren(...links.map((link) => {
    const row = document.createElement("li");
    const who = document.createElement("div");
    who.className = "who";
    const handle = document.createElement("span");
    handle.textContent = link.handle;
    const detail = document.createElement("span");
    detail.className = "muted";
    detail.textContent = `${link.bot.name || link.bot.id} · ${link.role === "guest" ? "Guest" : "Owner"}`;
    who.append(handle, detail);
    const unlink = document.createElement("button");
    unlink.type = "button";
    unlink.className = "plain";
    unlink.textContent = "Unlink";
    unlink.setAttribute("aria-label", `Unlink ${link.handle}`);
    unlink.addEventListener("click", () => remove(link, row));
    row.append(who, unlink);
    return row;
  }));
  $("links-empty").hidden = links.length > 0;
}

function renderStatus(status) {
  const allow = status.allowlist || {};
  $("allowlist").textContent = allow.text || "";
  $("allowlist").hidden = !allow.text;
  $("allow-empty").hidden = Boolean(allow.text);
  quiet("allow-error", allow.error ? "This file doesn't parse, so no one's messages are read." : "");
  $("allow-path").textContent = allow.path ? `Edit it in ${allow.path}.` : "";
  $("cap").textContent = `${status.dailyCap} a day, ${status.sentToday} sent today`;
}

async function refresh() {
  try {
    const [channels, status] = await Promise.all([call("api/_host/channels"), call("api/status")]);
    renderBots(channels.bots || []);
    renderLinks(channels.links || []);
    renderStatus(status);
  } catch {
    // The page keeps what it showed; the next refresh tries again.
  }
}

function tick() {
  const left = Math.max(0, Math.round((expiry - Date.now()) / 1000));
  if (!left) {
    clearInterval(ticker);
    $("code-note").textContent = "Expired.";
    return;
  }
  const minutes = Math.floor(left / 60);
  const seconds = String(left % 60).padStart(2, "0");
  $("code-note").textContent = `Text this code to the bot's iMessage address. Expires in ${minutes}:${seconds}.`;
}

async function make() {
  $("make").disabled = true;
  try {
    const made = await call("api/_host/channels/code", { bot: $("bot").value, guest: $("guest").checked });
    $("code-text").textContent = made.code;
    $("code").hidden = false;
    expiry = Date.now() + made.expiresIn * 1000;
    clearInterval(ticker);
    ticker = setInterval(tick, 1000);
    tick();
    quiet("link-error");
  } catch {
    quiet("link-error", "A code couldn't be made.");
  } finally {
    $("make").disabled = !$("bot").options.length;
  }
}

// Unlinking shows at once and comes back if the server refuses.
async function remove(link, row) {
  const next = row.nextSibling;
  row.remove();
  $("links-empty").hidden = $("links").children.length > 0;
  try {
    await call("api/_host/channels/unlink", { handle: link.handle });
    quiet("unlink-error");
  } catch {
    $("links").insertBefore(row, next);
    $("links-empty").hidden = true;
    quiet("unlink-error", `${link.handle} couldn't be unlinked.`);
  }
}

$("make").addEventListener("click", make);
refresh();
setInterval(refresh, 5000);
