import { createSignal } from "solid-js";

/** What the user chose. `system` follows `prefers-color-scheme`. */
export type ThemePreference = "light" | "dark" | "system";

const KEY = "one-theme";

function stored(): ThemePreference {
  try {
    const value = localStorage.getItem(KEY);
    return value === "light" || value === "dark" ? value : "system";
  } catch {
    return "system";
  }
}

function systemDark(): boolean {
  return typeof window !== "undefined" && window.matchMedia("(prefers-color-scheme: dark)").matches;
}

/** Whether a preference resolves to dark right now. */
export function resolvesDark(preference: ThemePreference): boolean {
  return preference === "dark" || (preference === "system" && systemDark());
}

const [preference, setPreferenceSignal] = createSignal<ThemePreference>(
  typeof window === "undefined" ? "system" : stored(),
);

/** The current preference, reactive. */
export { preference };

/** Applies a preference to the document and remembers it. */
export function setPreference(next: ThemePreference): void {
  setPreferenceSignal(next);
  try {
    if (next === "system") localStorage.removeItem(KEY);
    else localStorage.setItem(KEY, next);
  } catch {
    // Storage blocked: the choice lasts for this page only.
  }
  document.documentElement.classList.toggle("dark", resolvesDark(next));
}

/** Flips between light and dark (an explicit choice, no longer following the OS). */
export function toggle(): void {
  setPreference(document.documentElement.classList.contains("dark") ? "light" : "dark");
}

/** Keeps `system` in sync when the OS switches. Call once at startup. */
export function watchSystem(): () => void {
  const media = window.matchMedia("(prefers-color-scheme: dark)");
  const listener = () => {
    if (preference() === "system") {
      document.documentElement.classList.toggle("dark", media.matches);
    }
  };
  media.addEventListener("change", listener);
  return () => media.removeEventListener("change", listener);
}
