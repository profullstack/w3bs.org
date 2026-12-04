// Deliberately cache only static assets. Resolution, manifests and revocation
// state always require the network; offline UI never claims current validity.
const CACHE = 'w3bs-assets-v2';
const ASSETS = [
  '/assets/style.css',
  '/assets/tokens.css',
  '/assets/app.js',
  '/assets/desktop.js',
  '/assets/mark.svg',
  '/assets/offline.html',
];
self.addEventListener('install', (event) =>
  event.waitUntil(caches.open(CACHE).then((cache) => cache.addAll(ASSETS))),
);
self.addEventListener('activate', (event) =>
  event.waitUntil(
    caches
      .keys()
      .then((keys) =>
        Promise.all(
          keys
            .filter((key) => key.startsWith('w3bs-assets-') && key !== CACHE)
            .map((key) => caches.delete(key)),
        ),
      ),
  ),
);
self.addEventListener('fetch', (event) => {
  const url = new URL(event.request.url);
  if (event.request.method !== 'GET' || url.origin !== self.location.origin) return;
  if (ASSETS.includes(url.pathname))
    event.respondWith(fetch(event.request).catch(() => caches.match(event.request)));
  else if (event.request.mode === 'navigate')
    event.respondWith(fetch(event.request).catch(() => caches.match('/assets/offline.html')));
});

// W3BS Fleet Agents push (src/fleet-agents-routes.mjs). A "needs you" notification carries
// the question's one-time answer token, so its buttons (Android, desktop Chrome) answer
// straight from the notification; a tap anywhere else opens the session. iPhone (16.4+,
// app on the Home Screen) shows no buttons: a tap opens the session to answer there.
self.addEventListener('push', (event) => {
  let msg = {};
  try {
    msg = event.data ? event.data.json() : {};
  } catch {
    msg = { body: event.data ? event.data.text() : '' };
  }
  const data = msg.data ?? {};
  const options = {
    body: msg.body ?? '',
    icon: '/assets/mark.svg',
    badge: '/assets/mark.svg',
    tag: msg.tag,
    renotify: Boolean(msg.tag),
    requireInteraction: data.kind === 'prompt',
    data: { url: msg.url ?? '/fleet/agents', ...data },
    actions: (data.actions ?? []).slice(0, 2),
  };
  event.waitUntil(self.registration.showNotification(msg.title || 'W3BS', options));
});
self.addEventListener('notificationclick', (event) => {
  const n = event.notification;
  const data = n.data ?? {};
  n.close();
  if (event.action && event.action.startsWith('c:') && data.prompt && data.token) {
    const choice = event.action.slice(2);
    const label = (data.actions ?? []).find((a) => a.action === event.action)?.title ?? choice;
    event.waitUntil(
      fetch(`/api/fleet/agents/prompts/${encodeURIComponent(data.prompt)}/answer`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ choice, token: data.token }),
      })
        .then(async (r) => {
          const body = await r.json().catch(() => ({}));
          return self.registration.showNotification(r.ok ? `Sent: ${label}` : 'Not sent', {
            body: r.ok ? n.body : (body.error?.message ?? `The server answered ${r.status}.`),
            icon: '/assets/mark.svg',
            tag: n.tag,
            data: { url: data.url },
          });
        })
        .catch(() =>
          self.registration.showNotification('Not sent', { body: 'No connection. Open the session to answer.', tag: n.tag, data: { url: data.url } }),
        ),
    );
    return;
  }
  const target = new URL(data.url ?? '/fleet/agents', self.location.origin).href;
  event.waitUntil(
    (async () => {
      const windows = await self.clients.matchAll({ type: 'window', includeUncontrolled: true });
      const same = windows.find((w) => w.url === target);
      if (same) return same.focus();
      const any = windows.find((w) => new URL(w.url).origin === self.location.origin && 'navigate' in w);
      if (any) {
        await any.navigate(target);
        return any.focus();
      }
      return self.clients.openWindow(target);
    })(),
  );
});
