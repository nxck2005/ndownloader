"use strict";

const api = globalThis.browser ?? globalThis.chrome;
const HOST_NAME = "com.ndownloader.host";
const BROWSER_NAME = typeof globalThis.browser !== "undefined" ? "firefox" : "chromium";
const DEFAULT_SETTINGS = { enabled: true, minSizeKb: 0 };

function isHttpUrl(url) {
  return typeof url === "string" && /^https?:\/\//i.test(url);
}

function basenameOnly(path) {
  if (!path || typeof path !== "string") return null;
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts.length > 0 ? parts[parts.length - 1] : null;
}

async function getSettings() {
  const stored = await api.storage.local.get(DEFAULT_SETTINGS);
  return {
    enabled: Boolean(stored.enabled),
    minSizeKb: Math.max(0, Number(stored.minSizeKb) || 0),
  };
}

async function getCookieHeader(url) {
  try {
    const cookies = await api.cookies.getAll({ url });
    if (!cookies || cookies.length === 0) return null;
    return cookies.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch {
    return null;
  }
}

async function sendNative(message) {
  return api.runtime.sendNativeMessage(HOST_NAME, message);
}

async function captureDownload({ url, filename, referer, mimeType }) {
  if (!isHttpUrl(url)) return null;
  const cookies = await getCookieHeader(url);
  return sendNative({
    type: "capture_download",
    url,
    suggested_filename: basenameOnly(filename),
    referer: isHttpUrl(referer) ? referer : null,
    user_agent: navigator.userAgent || null,
    cookies,
    mime_type: mimeType || null,
    browser: BROWSER_NAME,
  });
}

function setupContextMenus() {
  if (!api.contextMenus) return;
  api.contextMenus.removeAll(() => {
    api.contextMenus.create({
      id: "ndownloader-download-link",
      title: "Download with ndownloader",
      contexts: ["link"],
    });
    api.contextMenus.create({
      id: "ndownloader-grab-link",
      title: "Send link to LinkGrabber",
      contexts: ["link"],
    });
  });
}

api.runtime.onInstalled.addListener(setupContextMenus);
api.runtime.onStartup?.addListener(setupContextMenus);

api.downloads.onCreated.addListener(async (item) => {
  const targetUrl = item.finalUrl || item.url;
  if (!isHttpUrl(targetUrl)) return;

  const settings = await getSettings();
  if (!settings.enabled) return;

  const minBytes = settings.minSizeKb * 1024;
  if (minBytes > 0 && item.totalBytes > 0 && item.totalBytes < minBytes) {
    return;
  }

  try {
    const resp = await captureDownload({
      url: targetUrl,
      filename: item.filename,
      referer: item.referrer,
      mimeType: item.mime,
    });
    if (resp && resp.status === "accepted") {
      await api.downloads.cancel(item.id);
      await api.downloads.erase({ id: item.id });
    }
  } catch {
    // Native host not installed or unreachable; let browser keep downloading.
  }
});

api.contextMenus?.onClicked.addListener(async (info) => {
  if (!isHttpUrl(info.linkUrl)) return;
  try {
    if (info.menuItemId === "ndownloader-download-link") {
      await captureDownload({
        url: info.linkUrl,
        filename: null,
        referer: info.pageUrl,
        mimeType: null,
      });
    } else if (info.menuItemId === "ndownloader-grab-link") {
      await sendNative({
        type: "grab_links",
        urls: [info.linkUrl],
      });
    }
  } catch {
    // Ignore when native host is unavailable.
  }
});

api.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  (async () => {
    try {
      if (msg?.action === "ping") {
        const resp = await sendNative({ type: "ping" });
        sendResponse({ ok: true, resp });
        return;
      }
      if (msg?.action === "show_window") {
        const resp = await sendNative({ type: "show_window" });
        sendResponse({ ok: resp?.status === "accepted", resp });
        return;
      }
      if (msg?.action === "grab_page_links") {
        const [tab] = await api.tabs.query({ active: true, currentWindow: true });
        if (!tab?.id) {
          sendResponse({ ok: false, error: "No active tab" });
          return;
        }
        const results = await api.scripting.executeScript({
          target: { tabId: tab.id },
          func: () => {
            const seen = new Set();
            const out = [];
            for (const a of document.querySelectorAll("a[href]")) {
              const href = a.href;
              if (/^https?:\/\//i.test(href) && !seen.has(href)) {
                seen.add(href);
                out.push(href);
              }
            }
            return out;
          },
        });
        const urls = results?.[0]?.result ?? [];
        if (urls.length === 0) {
          sendResponse({ ok: false, error: "No http(s) links found on this page" });
          return;
        }
        const resp = await sendNative({ type: "grab_links", urls });
        sendResponse({
          ok: resp?.status === "accepted",
          count: urls.length,
          error: resp?.status === "error" ? resp.message : null,
        });
        return;
      }
      sendResponse({ ok: false, error: "Unknown action" });
    } catch (err) {
      sendResponse({ ok: false, error: err?.message || String(err) });
    }
  })();
  return true;
});
