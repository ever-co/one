---
title: "Billing & Plans"
description: "Time-only billing: you pay for machine time, never for the software — no seat fees, no percentage fees, no markups."
sidebar_position: 6
---

Ever One™ bills by **time, and nothing else**. You pay for the machine time your projects use, metered by the minute, never for the software, which is open source and free to self-host. Billing is per **[team](/platform/teams)** and runs through **Stripe**: manage your plan, payment method and invoices from **Team → Billing**.

- **No seat fees.** Members are unlimited on every plan.
- **No percentage fees, no markups, no top-up fees.** Tax is added where it applies.
- **AI is passed through at cost**, or not billed at all when you bring your own key (BYOK).

## Compute rental estimates

The optional [rental simulator](/platform/rentals) lets a team compare hourly and per-second estimates for virtual machines and CI runners. Snapshot estimates use GiB and retention time. The simulator has its own test budget. Its holds and recorded usage never draw from your wallet, change your plan or appear on an invoice. No hardware is available for purchase through the simulator.

## Plans

Every team starts on the free **Hobby** plan, no card required. The plans differ by included minutes, limits, support and SSO:

| | **Hobby** | **Pro** | **Enterprise** |
|--|--|--|--|
| Price | Free | Time only, no seat fees | Contact sales |
| Members | Unlimited | Unlimited | Unlimited |
| Included server time each month | ✓ | More | Custom |
| Bring your own server | — | ✓ | ✓ |
| Bring your own cloud | — | ✓ | ✓ |
| Bring your own Kubernetes | — | — | ✓ |
| Support | Community | Priority | Dedicated |
| SSO | — | — | ✓ |

:::info[Numbers come with Ever One billing]

The exact included minutes per plan and the per-minute machine prices are set in the Ever One billing spec and published with it. This page states the model; it doesn't print numbers ahead of that spec.

:::

## What you pay for

Everything on the bill is time:

- **Ever-hosted machines.** Each machine in the public catalog has a per-minute price, for both ephemeral and dedicated machines. Most traffic is served prebaked or cached ([Tier 0–1](https://zero-docs.ever.co/concepts/render-tiers)) and uses little machine time; synthesis ([Tier 3](https://zero-docs.ever.co/concepts/render-tiers)) is the expensive exception.
- **Server time** (managed rendering, the runner and the hosted console). It is counted against your plan's included minutes first. Included minutes reset every month and don't roll over.
- **Bring your own** server, cloud or Kubernetes. Each server under management pays a **per-server time fee** ($3 per server per month). There is never a percentage of what you already pay your own provider.
- **AI.** Ever-provided model usage is passed through **at cost**, with no markup. With your own key it isn't billed at all, and with the offline provider (no model key) there is nothing to bill.

Keeping your [tier mix](/platform/observability#render-tier-mix) low, by letting the promotion loop bake hot routes, directly lowers your machine time.

## Prepaid wallet and spend cap

Usage is drawn from a **prepaid wallet**. Top-ups are taken **at face value**: a $100 top-up buys $100 of credit, with tax added on top where it applies, never taken out of your credit. Wallet credit never expires.

Every team starts with a **$100 spend cap**. We alert you at **75%**, and once the cap is reached we pause usage rather than charge past it.

## Manage your plan

Plan changes and the billing portal are **role-gated**: you need the team **admin** role or the `org:billing:manage` permission.

- **Upgrade / downgrade.** Choose a plan; a paid plan opens Stripe Checkout.
- **Billing portal.** Update your payment method and download invoices.
- **Cancel.** Downgrades to Hobby at the end of the current period; your projects keep running within Hobby's limits.

:::note

A **past-due** subscription keeps **full access** to its paid plan while payment is being resolved; nothing is restricted. Only a **canceled** subscription falls back to Hobby's limits, and your projects keep running within them.

:::

## Enterprise

**Enterprise** adds custom limits, bring-your-own Kubernetes, SSO and a dedicated support plan. It starts with a trial, and billing stays paused until you're ready. [Contact sales](mailto:sales@ever-zero.com).
