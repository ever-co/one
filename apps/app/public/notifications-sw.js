// Ever One notifications service worker (spec 038 / H17). A push message's body is `{title, body,
// url, tag, severity, id}`; it is shown as a notification, a newer one of the same `tag` replacing
// the older, and a click opens `url` (on this origin only).

self.addEventListener("push", (event) => {
  let message = {};
  try {
    message = event.data ? event.data.json() : {};
  } catch {
    message = { title: "Ever One", body: event.data ? event.data.text() : "" };
  }
  const title = message.title || "Ever One";
  event.waitUntil(
    self.registration.showNotification(title, {
      body: message.body || "",
      tag: message.tag || undefined,
      renotify: Boolean(message.tag),
      requireInteraction: message.severity === "critical",
      icon: "/favicon.svg",
      data: { url: message.url || "/notifications" },
    }),
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const wanted = new URL(event.notification.data?.url || "/notifications", self.location.origin);
  // A link elsewhere is not followed: the console's own pages only.
  const target = wanted.origin === self.location.origin ? wanted.href : self.location.origin;
  event.waitUntil(
    self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((windows) => {
      for (const client of windows) {
        if (client.url.startsWith(self.location.origin) && "focus" in client) {
          client.navigate(target);
          return client.focus();
        }
      }
      return self.clients.openWindow(target);
    }),
  );
});
