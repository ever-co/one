---
title: "Teams"
description: "Organizations, members and roles on Ever One."
sidebar_position: 1
---

A **Team** is the organization that owns everything on Ever One™: projects, deployments, environments and billing. When you first sign in you create or join a team, and every project belongs to exactly one team.

## Members & roles

Invite members from the team's settings, with a role. Each role gates what its holder can do:

| Role | Can do |
|------|--------|
| **Owner** | Everything, including deleting or transferring the team. |
| **Admin** | Manage members, billing, projects, deployments and domains; read the audit log and the access settings. |
| **Member** | Work within projects: create, change, attach and use what is in them. |
| **Viewer** | Read-only. A viewer sees the team's projects but cannot change them, and never touches billing. |
| **Guest** | Sees the team, and only what their role bindings name. |

To give someone more rights on one project, environment or resource only (deploy to staging but not production, say), use a **role binding**. Service accounts and deploy tokens for CI work the same way. See [Access control](/platform/access).

Every change is recorded in the team's [audit log](/platform/audit), and protected environments can ask for [approvals](/platform/approvals).

:::note

There are **no seat fees**: members are unlimited on every plan, whatever their role. You pay only for machine time. See [Billing](/billing).

:::

## Switching teams

If you belong to more than one team, switch the active team from the team switcher (top-left). The active team scopes the projects and usage you see, and the CLI acts on the team its API key belongs to.

## Single sign-on (Enterprise)

On the **Enterprise** plan, and on a self-hosted installation without [plan limits](/self-hosting#plan-limits-self-hosted-ever-one), a team can connect its own identity provider and require it. See [Single sign-on](/platform/single-sign-on).
