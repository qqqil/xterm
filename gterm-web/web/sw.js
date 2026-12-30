'use strict';

const CACHE = 'gterm-web-v1';
const PRECACHE = [
  '/',
  '/terminal',
  '/manifest.webmanifest',
  '/assets/style.css',
  '/assets/chat.css',
  '/assets/chat.js',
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

// 只管页面自己的静态资源；接口与 WebSocket 一律不碰。
// 先走网络（服务端带 ETag，没变只回 304），断网了才用缓存。
// 缓存优先会让每次发布后第一次打开跑的还是上一版的资源，所以不用。
// 用路径而不是 Request 当缓存键：导航请求（mode: navigate）不能直接拿来 put。
self.addEventListener('fetch', (event) => {
  const url = new URL(event.request.url);
  if (event.request.method !== 'GET' || url.origin !== self.location.origin) return;
  if (url.pathname !== '/' && url.pathname !== '/terminal' && url.pathname !== '/manifest.webmanifest' && !url.pathname.startsWith('/assets/')) return;

  event.respondWith(
    caches.open(CACHE).then(async (cache) => {
      const key = url.pathname;
      try {
        const response = await fetch(event.request);
        if (response.ok) {
          try { await cache.put(key, response.clone()); } catch (_) { /* 存不进去不影响本次响应 */ }
        }
        return response;
      } catch (err) {
        const cached = await cache.match(key);
        if (cached) return cached;
        throw err;
      }
    })
  );
});
