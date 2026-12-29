// Opens the app from the phone, with or without a connection. The server puts a hash
// of the page in VERSION, so a new deployment installs a new worker and a new page.
const SHELL = 'shell-VERSION';

self.addEventListener('install', (e) => {
  const files = ['/', '/icon.svg'].map((f) => new Request(f, { cache: 'reload' }));
  e.waitUntil(caches.open(SHELL).then((c) => c.addAll(files)).then(() => self.skipWaiting()));
});

self.addEventListener('activate', (e) => {
  e.waitUntil((async () => {
    for (const name of await caches.keys()) if (name.startsWith('shell-') && name !== SHELL) await caches.delete(name);
    await self.clients.claim();
  })());
});

self.addEventListener('fetch', (e) => {
  const url = new URL(e.request.url);
  if (e.request.method !== 'GET') return;
  const shell = url.origin === location.origin && ['/', '/icon.svg'].includes(url.pathname);
  // The page saves the thumbnails. Their addresses are signed anew each time, hence ignoreSearch.
  const thumb = url.origin !== location.origin && url.pathname.includes('/thumbs/') && e.request.destination === 'image';
  if (!shell && !thumb) return;
  e.respondWith(caches.open(shell ? SHELL : 'thumbs')
    .then((c) => c.match(e.request, { ignoreSearch: true, ignoreVary: true }))
    .then((hit) => hit || fetch(e.request)));
});
