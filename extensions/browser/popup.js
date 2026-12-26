"use strict";

const api = globalThis.browser ?? globalThis.chrome;
const DEFAULT_SETTINGS = { enabled: true, minSizeKb: 0 };

const statusEl = document.getElementById("status");
const enabledEl = document.getElementById("enabled");
const minSizeEl = document.getElementById("minSizeKb");
const grabPageBtn = document.getElementById("grabPage");
const openAppBtn = document.getElementById("openApp");
const noteEl = document.getElementById("note");

function setNote(text) {
  noteEl.textContent = text;
}

async function init() {
  const settings = await api.storage.local.get(DEFAULT_SETTINGS);
  enabledEl.checked = Boolean(settings.enabled);
  minSizeEl.value = String(Math.max(0, Number(settings.minSizeKb) || 0));

  const ping = await api.runtime.sendMessage({ action: "ping" });
  if (ping?.ok && ping.resp?.status === "pong") {
    statusEl.textContent = `Connected to ndownloader ${ping.resp.version}`;
  } else {
    statusEl.textContent = "Not connected. Click Set up in ndownloader Settings.";
  }
}

enabledEl.addEventListener("change", () => {
  api.storage.local.set({ enabled: enabledEl.checked });
});

minSizeEl.addEventListener("change", () => {
  const value = Math.max(0, Number(minSizeEl.value) || 0);
  minSizeEl.value = String(value);
  api.storage.local.set({ minSizeKb: value });
});

grabPageBtn.addEventListener("click", async () => {
  setNote("Collecting links…");
  const res = await api.runtime.sendMessage({ action: "grab_page_links" });
  if (res?.ok) {
    setNote(`Sent ${res.count} link(s) to LinkGrabber.`);
  } else {
    setNote(res?.error || "Could not send links.");
  }
});

openAppBtn.addEventListener("click", async () => {
  const res = await api.runtime.sendMessage({ action: "show_window" });
  setNote(res?.ok ? "Focused ndownloader." : res?.error || "Could not reach ndownloader.");
});

init();
