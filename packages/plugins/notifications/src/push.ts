import { api } from "@ever-one/plugin-sdk";

/** The service worker that shows a push message and opens its link (`apps/app/public`). */
export const SERVICE_WORKER = "/notifications-sw.js";

/** A VAPID public key (base64url) as the bytes `PushManager.subscribe` takes. */
export function keyBytes(base64url: string): Uint8Array<ArrayBuffer> {
  const padded = base64url.replace(/-/g, "+").replace(/_/g, "/");
  const text = atob(padded + "=".repeat((4 - (padded.length % 4)) % 4));
  const bytes = new Uint8Array(new ArrayBuffer(text.length));
  for (let i = 0; i < text.length; i += 1) bytes[i] = text.charCodeAt(i);
  return bytes;
}

/**
 * Subscribes this browser to the signed-in person's push notifications: registers the service
 * worker, asks the person's permission, subscribes with the installation's VAPID key and hands the
 * subscription to `/v1/notifications/webpush`.
 */
export async function subscribeThisBrowser(
  publicKey: string,
  label: string,
  minSeverity: string,
): Promise<void> {
  if (!("serviceWorker" in navigator) || !("PushManager" in window)) {
    throw new Error("This browser cannot receive push notifications.");
  }
  const permission = await Notification.requestPermission();
  if (permission !== "granted") {
    throw new Error("Notifications are blocked for this site: allow them in the browser first.");
  }
  const registration = await navigator.serviceWorker.register(SERVICE_WORKER);
  await navigator.serviceWorker.ready;
  const subscription = await registration.pushManager.subscribe({
    userVisibleOnly: true,
    applicationServerKey: keyBytes(publicKey),
  });
  const json = subscription.toJSON();
  await api.post("/v1/notifications/webpush", {
    endpoint: json.endpoint,
    keys: json.keys,
    label: label || browserName(),
    min_severity: minSeverity,
  });
}

/** A default label: the browser and system, as far as the user agent says. */
function browserName(): string {
  const ua = navigator.userAgent;
  const browser = /Edg\//.test(ua)
    ? "Edge"
    : /Firefox\//.test(ua)
      ? "Firefox"
      : /Chrome\//.test(ua)
        ? "Chrome"
        : /Safari\//.test(ua)
          ? "Safari"
          : "Browser";
  const system = /Windows/.test(ua)
    ? "Windows"
    : /Mac OS X/.test(ua)
      ? "macOS"
      : /Android/.test(ua)
        ? "Android"
        : /Linux/.test(ua)
          ? "Linux"
          : "";
  return system ? `${browser} on ${system}` : browser;
}
