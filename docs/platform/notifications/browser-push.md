---
title: "Browser"
description: "Ever One notifications by browser."
sidebar_position: 5
---

Shows a person's notifications in their **browsers**, even when the console is closed: Web Push, encrypted end to end to the browser.

## Add a browser

On **Notifications → Settings**, under **Your devices**, name the browser, pick the least severity it shows (critical by default), and press **Add this browser**. The browser asks permission, then subscribes. A person has at most 20 browsers.

A browser shows a notice that reaches its least severity when the person's settings send that kind of notice to their devices (`+push`, or no setting of their own), outside their quiet hours. A newer message about the same condition replaces the older one; a critical one stays until dismissed; a click opens the console.

## Remove a browser

**Remove** on the settings page. A browser whose push service says it is gone is removed by itself.
