"use strict";
const pin = location.hash.slice(1);
history.replaceState(null, "", location.pathname);
const context = document.querySelector("#context");
const group = document.querySelector("#people");
const section = document.querySelector("section");
let busy = false;
function capture(id, kind, singular, plural, describe) {
  const panel = document.getElementById(id);
  const refresh = panel.querySelector("button");
  const count = panel.querySelector("[role=status]");
  const entries = panel.querySelector("ol");
  async function update() {
    if (refresh.disabled) return;
    refresh.disabled = true;
    try {
      const reply = await fetch(location.pathname, {
        method: "POST", headers: {"X-Ever-Preview": pin, "X-Ever-Outbox": kind},
        mode: "same-origin", credentials: "omit", redirect: "error"
      });
      if (!reply.ok) throw new Error();
      const items = await reply.json();
      entries.replaceChildren();
      panel.hidden = !Array.isArray(items);
      if (panel.hidden) return;
      count.textContent = items.length === 0 ? "No " + plural + " yet" :
        items.length === 1 ? "One " + singular : items.length + " " + plural + ", newest first";
      for (const entry of items) {
        const [title, metadata, body] = describe(entry);
        // Only text nodes for App content, including text that looks like markup.
        const item = document.createElement("li");
        const details = document.createElement("details");
        const summary = document.createElement("summary");
        const info = document.createElement("p");
        const text = document.createElement("pre");
        summary.textContent = title;
        info.textContent = metadata;
        text.textContent = body;
        details.append(summary, info, text);
        item.append(details);
        entries.append(item);
      }
    } catch {
      entries.replaceChildren();
      count.textContent = "Could not load " + plural + ". Check the preview and try again.";
    } finally {
      refresh.disabled = false;
    }
  }
  refresh.addEventListener("click", update);
  return update;
}

const mail = capture("outbox", "list", "message", "messages",
  message => [message.subject, "To " + message.to.join(", "), message.text]);
const events = capture("events", "events", "event", "events",
  event => [event.name, event.time + " · " + event.id, JSON.stringify(event.data, null, 2)]);

async function show(person) {
  if (busy) return;
  if (!/^[\w-]{43}$/.test(pin)) {
    context.textContent = "Open the local preview link printed by ever one dev";
    return;
  }
  busy = true;
  try {
    const headers = { "X-Ever-Preview": pin };
    if (person) headers["X-Ever-Person"] = person;
    const reply = await fetch(location.pathname, {
      method: "POST", headers, mode: "same-origin", credentials: "omit", redirect: "error"
    });
    if (!reply.ok) throw new Error();
    const {app, current, people} = await reply.json();
    context.textContent = "Previewing " + app + " as " + current +
      ". Choose a person, then refresh your App tab. This choice applies to local previews of this folder on this computer.";
    document.querySelector("code").textContent = "ever one dev as " + current;
    if (!group.childElementCount) {
      for (const name of people) {
        const button = document.createElement("button");
        const label = document.createElement("span");
        label.textContent = button.value = name;
        button.append(label, document.createElement("span"));
        button.addEventListener("click", () => show(name));
        group.append(button);
      }
    }
    for (const button of group.children) {
      const active = button.value === current;
      button.setAttribute("aria-pressed", active ? "true" : "false");
      button.lastElementChild.textContent = active ? "Current" : "Switch";
    }
    section.hidden = false;
    if (!person) { void mail(); void events(); }
  } catch {
    section.hidden = true;
    context.textContent = "Preview unavailable. Check the terminal and reopen the current link.";
  } finally {
    busy = false;
  }
}
window.addEventListener("focus", () => show());
show();
