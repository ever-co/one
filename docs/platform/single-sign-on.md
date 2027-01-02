---
title: "Single sign-on"
description: "Connect your team's own OpenID Connect identity provider: verified email domains, just-in-time members, sessions bound to the team, and a requirement every member and key must meet."
sidebar_position: 10
---

On the **Enterprise** plan, and on a self-hosted installation without [plan limits](/self-hosting#plan-limits-self-hosted-ever-one), a team can connect its own **OpenID Connect** identity provider (Okta, Microsoft Entra ID, Google Workspace, Keycloak, Auth0 and others). Members then sign in to the team through it, and the team can **require** it.

:::note[What your identity provider can and cannot do]

Your identity provider is run by your admins, so Ever One™ bounds what it can do:

- It signs people in to **your team only**. A session it creates cannot reach anyone's personal workspace, their other teams or their account settings.
- It never takes over an existing Ever One account by email. People who already have an account connect it themselves, from their own session.
- It creates new accounts only for addresses in **domains your team has verified** by DNS.

:::

## Connect your identity provider

Open **Settings → Single sign-on** (you need the `sso-oidc:manage` permission; owners and admins have it).

1. **Create an application** in your identity provider: an OpenID Connect web application using the authorization code flow. Ever One always uses PKCE.
2. **Enter its details:** a label people will see ("Acme SSO"), the **issuer URL**, the **client ID**, and the **client secret** if the application has one. Ever One fetches the issuer's discovery document and shows the **redirect URI** to register with your provider. The issuer must be reachable over HTTPS on a public address.
3. **Test and connect.** Sign in through your provider from the settings page. This connects your own account and turns the configuration from *draft* to *active*.

The client secret is write-only: it is stored encrypted and never shown again. You can replace it at any time without signing anyone out. The issuer and client ID cannot be changed. To move to another provider, delete this one and connect the new one.

## Verify your email domains

Under **Domains**, add each email domain your people use, such as `acme.com`. Ever One gives you a TXT record to publish:

| Name | Value |
|---|---|
| `_ever-sso.acme.com` | `ever-sso=<token>` |

Once the record is published, select **Verify**. A domain belongs to one team at a time. Public suffixes (`com`, `co.uk`, `github.io`) and Ever's own domains cannot be claimed. Ever One re-checks verified domains every day. If the record disappears, the domain becomes **failed** and stops admitting new people until it is verified again. Existing members keep their access.

## Who can sign in

| Who | What happens |
|---|---|
| A member who connected their account | They sign in to the team through your provider. |
| An existing member who has not connected yet | They sign in their usual way, then use **Connect** in the team (or the account page) to link their identity. |
| Someone invited to the team | If their address is in a verified domain, signing in through your provider creates their account and accepts the invitation. |
| Someone new in a verified domain | With **just-in-time members** on, they get an account and join with the role you chose (viewer, member, or a custom role, never owner or admin). With it off, they are asked to get an invitation. |
| An address someone already uses | Refused. That person signs in their usual way and connects. |
| A removed member | Refused until they are invited again. |

People find your team's sign-in at **Sign in → Sign in with SSO**, by their work email or the team's name.

A session that signed in through your provider lasts for the hours you set (12 by default, up to 30 days). It reaches your team only. Account settings, Git connections, creating teams and accepting other teams' invitations need the person's full sign-in.

Work started from such a session (a console, a deploy, a plugin change) never uses the person's own Git connection: a public repository is cloned without credentials, and a private one asks for their full sign-in. A CLI key approved from it cannot get the person's GitHub token, and listing, creating or importing the person's own repositories needs their full sign-in too.

## Require it

Turn on **Require single sign-on** once your own session has signed in through the provider (the switch stays off until then, so you cannot lock yourself out). With it on:

- A member signed in another way is asked to verify through your provider. This adds a proof to their session for the session hours, and their personal workspace and other teams keep working.
- **API keys** issued before the requirement stop working in the team; members issue new ones after verifying. CLI keys approved in a single sign-on session last 30 days.

The **owner** can always turn the requirement off, even when the provider is down and from a session that did not use it. Every admin gets an email when that happens, and it is recorded in the audit log.

## Remove access

- **Unlink one person** from **Members connected**: their single sign-on sessions, proofs and keys end at once.
- **Delete the configuration**: every session, proof and key that came from it ends at once, open pages included, and the requirement is lifted.
- **Remove a member** from the team: their single sign-on sessions end, and your provider cannot add them back.

Every change is recorded in the team's audit log.

## Self-hosting

The `sso-oidc` plugin is in the default build. Its settings go under `"sso-oidc"` in `ONE_PLUGIN_CONFIG`:

| Setting | Default | Meaning |
|---|---|---|
| `allow_private` | `false` | Allow identity providers on private addresses, such as an on-premises Keycloak. |
| `timeout_ms` | `10000` | Time limit for each call to an identity provider. |
| `reserved_zones` | `["ever.app", "ever.sh", "ever.co"]` | Domains no team may verify, in addition to your public URL's host. |

For local development and tests, the `oidc-fake` plugin is an identity provider that signs in whoever you tell it to. It only starts when the public URL is a loopback address.
