import { render, screen } from "@solidjs/testing-library";
import { describe, expect, it } from "vitest";
import { Avatar, Badge, Button, EmptyState, PageHeader } from "./index";

describe("ui kit", () => {
  it("renders a primary button with the action colour and a loading state", () => {
    render(() => <Button loading>Save</Button>);
    const button = screen.getByRole("button", { name: /save/i });
    expect(button.className).toContain("bg-action");
    expect(button).toHaveProperty("disabled", true);
    expect(button.getAttribute("aria-busy")).toBe("true");
  });

  it("falls back to initials when an avatar has no picture", () => {
    render(() => <Avatar name="Ana Lopez" />);
    expect(screen.getByTitle("Ana Lopez").textContent).toBe("AL");
  });

  it("renders page headers and empty states", () => {
    render(() => (
      <>
        <PageHeader title="Projects" description="Everything in this team." />
        <EmptyState title="No projects yet" />
        <Badge tone="success">Live</Badge>
      </>
    ));
    expect(screen.getByRole("heading", { name: "Projects" })).toBeTruthy();
    expect(screen.getByText("No projects yet")).toBeTruthy();
    expect(screen.getByText("Live").className).toContain("rounded-full");
  });
});
