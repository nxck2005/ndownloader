"use strict";

const api = globalThis.browser ?? globalThis.chrome;
const HOST_NAME = "com.ndownloader.host";
const BROWSER_NAME = api.runtime.getURL("").startsWith("moz-extension:") ? "firefox" : "chromium";
const DEFAULT_SETTINGS = { enabled: true, minSizeKb: 0 };
const METHOD_TTL_MS = 30_000;

// Maps recent request URLs to their latest HTTP method so POST-triggered
// downloads are left to the browser while POST -> 302/303 -> GET redirects
// remain capturable.
const recentRequestMethods = new Map();

function pruneRequestMethods(now) {
  for (const [url, entry] of recentRequestMethods) {
    if (now - entry.at > METHOD_TTL_MS) {
      recentRequestMethods.delete(url);
    }
  }
}

function recordRequestMethod(url, method) {
  if (!isHttpUrl(url) || !method) return;
  const now = Date.now();
  if (recentRequestMethods.size > 100) {
    pruneRequestMethods(now);
  }
  recentRequestMethods.set(url, {
    method: String(method).toUpperCase(),
    at: now,
  });
}

function isNonGetDownload(item) {
  const now = Date.now();
  const targetUrl = item.finalUrl || item.url;
  const entry = recentRequestMethods.get(targetUrl);
  if (!entry || now - entry.at > METHOD_TTL_MS) {
    return false;
  }
  return entry.method !== "GET";
}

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

// The app shows this browser as connected once it gets a ping with its name.
function pingApp() {
  return sendNative({ type: "ping", browser: BROWSER_NAME });
}

function onBrowserReady() {
  setupContextMenus();
  // Fails when the app is not set up yet.
  pingApp().catch(() => {});
}

api.runtime.onInstalled.addListener(onBrowserReady);
api.runtime.onStartup?.addListener(onBrowserReady);

api.webRequest?.onBeforeRequest.addListener(
  (details) => {
    recordRequestMethod(details.url, details.method);
  },
  { urls: ["http://*/*", "https://*/*"] }
);

// Also record in onHeadersReceived (just before downloads.onCreated) so slow
// POST responses (>30s) or MV3 service-worker restarts do not lose the method.
api.webRequest?.onHeadersReceived.addListener(
  (details) => {
    recordRequestMethod(details.url, details.method);
  },
  { urls: ["http://*/*", "https://*/*"] }
);

api.downloads.onCreated.addListener(async (item) => {
  const targetUrl = item.finalUrl || item.url;
  if (!isHttpUrl(targetUrl)) return;
  if (isNonGetDownload(item)) return;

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
        const resp = await pingApp();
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
