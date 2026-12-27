// Runs synchronously in <head> before first paint (served as /theme-init.js; CSP forbids inline
// scripts). Light is the default; dark when the stored choice says so, or when there is no stored
// choice and the OS prefers dark. Kept tiny and dependency-free on purpose.
(() => {
  try {
    const stored = localStorage.getItem("one-theme");
    const dark =
      stored === "dark" ||
      ((stored === null || stored === "system") &&
        window.matchMedia("(prefers-color-scheme: dark)").matches);
    document.documentElement.classList.toggle("dark", dark);
  } catch {
    // Storage blocked: keep the light default.
  }
})();
