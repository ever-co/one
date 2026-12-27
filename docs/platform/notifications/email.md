---
title: "Email"
description: "Ever One notifications by email."
sidebar_position: 4
---

Sends each notice to people by email: the members the channel names, and its fixed addresses once confirmed.

## Who receives it

Choose the channel's recipients: **owners**, **admins**, **members**, **every member who may see what a notice is about**, **whoever did it**, or the holders of a **permission** (`billing:manage`). A member receives only notices about what they may see, and their own settings may keep a notice to the inbox or off.

**Fixed addresses** (an on-call list, a shared mailbox) are sent a link to confirm. The link opens a page whose button confirms; an address hears nothing until it does, and a link expires after 7 days.

## The team's own mail server

By default the installation's mail sends it. A team may send through its **own SMTP server** (`smtps://user:password@smtp.example.com`, or `smtp://…?tls=required`) or its **own Resend account** (an API key), from a sender that server accepts. Its URL or key is sealed with the channel, and each message names the channel rather than carrying it. A team's server must be on a public address and use TLS (on a self-hosted installation, the operator's allowed ranges may be reached without TLS).

## Digests and quiet hours

A rule may send to the digest instead of at once, and each person's quiet hours hold notices until they end: both arrive as one email (daily at a time, or hourly, in the person's time zone).
