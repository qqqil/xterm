'use strict';

const CACHE = 'gterm-web-v1';
const PRECACHE = [
  '/',
  '/manifest.webmanifest',
  '/assets/style.css',
  '/assets/app.js',
  '/assets/vendor/xterm.js',
  '/assets/vendor/xterm.css',
  '/assets/vendor/addon-fit.js',
  '/assets/icon-192.png',
  '/assets/icon-512.png',
];

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches.open(CACHE).then((cache) => cache.addAll(PRECACHE)).then(() => self.skipWaiting())
  );
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((key) => key !== CACHE).map((key) => caches.delete(key))))
      .then(() => self.clients.claim())
  );
});

// 静态资源：先给缓存，同时后台刷新；接口与 WebSocket 一律不碰。
// 用路径而不是 Request 当缓存键：导航请求（mode: navigate）不能直接拿来 put。
self.addEventListener('fetch', (event) => {
  const url = new URL(event.request.url);
  if (event.request.method !== 'GET' || url.origin !== self.location.origin) return;
  if (url.pathname.startsWith('/api/') || url.pathname.startsWith('/ws')) return;

  event.respondWith(
    caches.open(CACHE).then(async (cache) => {
      const key = url.pathname;
      const cached = await cache.match(key);
      const fresh = fetch(event.request, { cache: 'no-store' })
        .then((response) => {
          if (response.ok) cache.put(key, response.clone());
          return response;
        })
        .catch(() => cached);
      return cached || fresh;
    })
  );
});
