// @vitest-environment happy-dom
import { beforeEach, describe, expect, it } from "vitest";
import { resolvesDark, setPreference, toggle } from "./index";

describe("theme", () => {
  beforeEach(() => {
    localStorage.clear();
    document.documentElement.classList.remove("dark");
  });

  it("is light unless told otherwise", () => {
    expect(resolvesDark("light")).toBe(false);
    expect(resolvesDark("dark")).toBe(true);
  });

  it("remembers an explicit choice and applies it", () => {
    setPreference("dark");
    expect(localStorage.getItem("one-theme")).toBe("dark");
    expect(document.documentElement.classList.contains("dark")).toBe(true);
    toggle();
    expect(localStorage.getItem("one-theme")).toBe("light");
    expect(document.documentElement.classList.contains("dark")).toBe(false);
  });

  it("forgets the choice when following the system", () => {
    setPreference("dark");
    setPreference("system");
    expect(localStorage.getItem("one-theme")).toBeNull();
  });
});
