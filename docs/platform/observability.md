---
title: "Observability"
description: "Logs, render-tier mix, and provenance for every hosted render."
sidebar_position: 6
---

Ever One™ gives every render three kinds of visibility: **what happened** (logs), **how it was served** (tier mix), and **why it says what it says** (provenance).

## Logs

In the dashboard, **Project → Logs** streams a project's render and server logs with a **live tail** (real-time streaming over the durable relay) on top of filtered history. Filters cover level, source, deployment, time range, and whether a request was degraded. Logs include the request, the [render tier](https://zero-docs.ever.co/concepts/render-tiers) that served it, cache outcome, and any degradation.

The **Degraded** column says how a request was served below its normal path, as the framework reports it: `safe-template` (the generated plan failed validation, so the safe template served), `claims-stripped` (ungrounded claims were removed), `heal-fallback` (a fallback served after the heal loop ran out), `skeleton` (the route was still building) or `offline-agent` (no model was set up, so the offline provider answered). A newer kind shows as the framework sends it. A short detail appears under a kind only where message bodies are kept; otherwise only the kinds are stored.

A second, org-wide **Logs** page (`/logs`) aggregates logs across *all* of the active team's projects in one stream — distinct from the per-project **Project → Logs** view.

## Render-tier mix

Each response carries diagnostic headers:

```text
x-ever-tier: 1        # which tier served this request (0 static · 1 cached · 2 template-fill · 3 synthesis)
x-ever-cache: hit     # exact/semantic cache outcome
```

Together these give a deployment's **tier mix** — the share of traffic served prebaked/cached vs. synthesized. A healthy production site serves most traffic from Tiers 0–1 with no inference, which is also what keeps your [usage](/billing) low.

## Provenance

Because every render is grounded with provenance (Constitution [Principle 5](https://zero-docs.ever.co/concepts/the-constitution)), you can ask *why* any page says what it says, and get the facts, skills and data source that produced that render. A rendered claim is always traceable back to the exact fact records behind it — no black-box generation.

## In an Ever Zero repo, with the `0` CLI

In a linked data repo, the Ever Zero CLI, `0` ([which is which](/#two-command-lines)), shows all three. `ever-one` has no command for a site's render logs, tier mix or provenance.

```bash
0 logs                               # stream render + server logs for the active project
0 logs --follow <deployment>         # tail logs for a specific deployment
0 inspect <deployment>               # the tier mix, with the render config and route table
0 why https://your-site.com/about    # the facts, skills and data source behind that render
```

## Metrics & errors

Ever One is instrumented with **PostHog** (product analytics) and **Sentry** (error tracking) out of the box, so dashboard usage and server errors are captured without any wiring on your part. Enterprise plans can route these to your own sinks.
