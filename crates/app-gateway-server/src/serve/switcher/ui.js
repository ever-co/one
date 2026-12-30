"use strict";
const pin = location.hash.slice(1);
history.replaceState(null, "", location.pathname);
const context = document.querySelector("#context");
const group = document.querySelector("#people");
const section = document.querySelector("section");
let busy = false;
const outbox = document.querySelector("#outbox");
const letters = document.querySelector("#letters");
const count = document.querySelector("#count");
const refresh = document.querySelector("#refresh");

async function mail() {
  refresh.disabled = true;
  try {
    const reply = await fetch(location.pathname, {
      method: "POST", headers: {"X-Ever-Preview": pin, "X-Ever-Outbox": "list"},
      mode: "same-origin", credentials: "omit", redirect: "error"
    });
    if (!reply.ok) throw new Error();
    const messages = await reply.json();
    letters.replaceChildren();
    outbox.hidden = !Array.isArray(messages);
    if (outbox.hidden) return;
    count.textContent = messages.length === 0 ? "No messages yet" :
      messages.length === 1 ? "One message" : messages.length + " messages, newest first";
    for (const message of messages) {
      // Only text nodes for App content, including text that looks like markup.
      const item = document.createElement("li");
      const details = document.createElement("details");
      const subject = document.createElement("summary");
      const recipients = document.createElement("p");
      const text = document.createElement("pre");
      subject.textContent = message.subject;
      recipients.textContent = "To " + message.to.join(", ");
      text.textContent = message.text;
      details.append(subject, recipients, text);
      item.append(details);
      letters.append(item);
    }
  } catch {
    letters.replaceChildren();
    count.textContent = "Messages unavailable. Check the preview and try again.";
  } finally {
    refresh.disabled = false;
  }
}
refresh.addEventListener("click", mail);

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
    if (!person && !refresh.disabled) void mail();
  } catch {
    section.hidden = true;
    context.textContent = "Preview unavailable. Check the terminal and reopen the current link.";
  } finally {
    busy = false;
  }
}
window.addEventListener("focus", () => show());
show();
