// Minimal PWA service worker: enables installability without caching authenticated
// API responses or interfering with OIDC login/logout redirects.
"use strict";

self.addEventListener("install", () => {
  self.skipWaiting();
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) => Promise.all(keys.map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
});

// ponytail: pass-through only; add offline shell caching only if an offline read-only mode is needed.
self.addEventListener("fetch", () => {});
