"use strict";
const pin = location.hash.slice(1);
history.replaceState(null, "", location.pathname);
const context = document.querySelector("#context");
const group = document.querySelector("#people");
const section = document.querySelector("section");
let busy = false;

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
  } catch {
    section.hidden = true;
    context.textContent = "Preview unavailable. Check the terminal and reopen the current link.";
  } finally {
    busy = false;
  }
}
window.addEventListener("focus", () => show());
show();
