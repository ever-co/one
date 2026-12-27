# Spec H55: Single-machine and home mode — Ever One installed on one PC or home server from a desktop installer, running apps and AI models on that machine, reachable at home without a public address

**Parents:** [H35](../056-self-host/spec.md) (installer, release manifest, channels, instance settings, restore),
[H22](../043-service-catalog/spec.md) (templates, `service` kind, curation), [H46](../067-inference-fleet/spec.md)
(decisions 5–11 and 54: the inference role and Fire), [H47](../068-connectivity/spec.md) (decisions 29–33: relay
tunnels), [H41](../062-edge-security/spec.md) (decisions 32–38: protection policies, share links),
[H04](../025-node-agent/spec.md), [H05](../026-node-runtime/spec.md), [H06](../027-edge-domains-tls/spec.md),
[H15](../036-backups-restore/spec.md), [H17](../038-notifications/spec.md), [H23](../044-access-control/spec.md),
[H25](../046-console-ux/spec.md); the H55 row of the [README](../hosting/README.md). Ever One also runs on local PCs (one
or a few): an installer sets it up on the PC and asks the person whether this PC also runs the apps and AI models
(inference) or serves only as the control plane.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The home profile**: one binary, a named set of defaults (dormant plugins, memory targets, one workspace) | plugin `home` (`p_home`), H35's `instance` settings (`instance.profile`) |
| **The desktop app**: setup window, tray, background daemon; signed installers; updates; uninstall | `apps/desktop` (Tauri 2, MIT/Apache-2.0), `crates/desktop`, `crates/installer` (H35, grown) |
| **A managed Linux environment on Windows and macOS** | contract crate `crates/hostvm`; providers `hostvm-wsl`, `hostvm-krun`, `hostvm-fake` |
| **The setup conversation**, including "does this machine also run AI models?" (hands over to H46) | `crates/installer::setup`, `p_home.setups` |
| **Local names, a local certificate authority, LAN and outside access** with no router port opened | contract `lan` + `lan-mdns`, `lan-fake`; `issuer-local` (H47's `issuer` contract); H47 tunnels + H41 policies |
| **The app-store experience** on H22's catalog: one click, the addon contract, health in plain words, safe updates | `home` + additive template fields in `crates/contracts/catalog` |
| **One sign-on in front of every app**: One as an OpenID Connect provider, a login wall for the rest, a home screen | new plugin `idp` (`p_idp`); `home` launcher and grants |
| **People and small-setup roles**, the backup wizard, phone notifications | `home`; H23 roles; H15 destinations; H17 channels |
| **More machines and device fleets** (pairing with approval; fleets as a later phase with the contract now) | `home` pairing; new plugin `fleets` (`p_fleets`); H04 additions |

## 2. User scenarios

1. **One PC, ten minutes (P1).** On a Windows 11 PC the owner runs the signed installer, names the
   machine `ever`, ticks "run apps" and "run AI models", keeps "devices in my home", skips backups, and creates a
   passkey. `https://ever.local` opens the home screen; three apps installed from the store open with one sign-on;
   Ever Fire is installed by H46's program and a local model answers. *Test:* the scripted setup (`--answers`) on
   `hostvm-fake` and `fire-fake`; nightly on a real Windows VM, a macOS runner and Ubuntu.
2. **A home server with no screen (P1).** `curl … | sh -s -- --profile home --name attic` on a small aarch64 board:
   the same conversation runs in the terminal and ends with a claim link. *Test:* `install-sandbox` (H35) with the
   home profile; idle memory under decision 5's target.
3. **A phone on the sofa (P1).** A family member scans the QR code on the home screen, trusts the local authority
   once, signs in with a passkey and sees only the two apps granted to her. *Test:* e2e with two accounts; a third
   app answers 403 from the wall and `access_denied` from `idp`.
4. **An update goes wrong (P1).** The nightly update of a notes app starts, migrates its data and then fails health.
   One rolls back the version **and** restores the backup taken before the update; the owner's phone gets one
   notice. *Test:* a template revision whose new image corrupts a marker file; marker and version return.
5. **Reachable from outside, safely (P1).** The owner switches "publish outside home" on for one app. It gets a
   generated domain through a relay; a stranger sees One's sign-in page, a webhook path of the app stays open, the
   router was never touched. *Test:* `connectivity` fakes; an unauthenticated request never reaches the app; the
   `public_paths` control does.
6. **A second PC (P2).** The owner clicks "Add a machine", types the 8-character code on a second PC, sees the same
   six-word fingerprint on both screens and approves; the second PC is chosen to run AI models only. *Test:* pairing
   e2e with two agents; a wrong code five times locks the code; an unapproved machine receives no command.
7. **The laptop sleeps (P2).** The lid closes for nine hours. On wake no alert fires, the missed backup runs once,
   local names answer again within 30 s. *Test:* the fake clock and `power` frames; zero notifications (control: a
   real outage of the same length does notify).
8. **What is wrong? (P2).** An app does not start; its tile says "Stopped: the machine ran out of memory (needs
   2 GiB, 1.1 GiB free). Stop another app or give this one the Small size." *Test:* the cause table of decision 39
   against H05 fake exit reasons.
9. **Growing up (P2).** The owner adds a rented server, sets `instance.profile` to `server`, and later restores the
   control plane onto that server; apps on the PC keep running. *Test:* profile switch wakes dormant plugins without
   a reinstall; H35's restore path with the home data set.

## 3. Decisions

### 3.1 Ownership and the profile

| # | Decision |
|---|---|
| 1 | **Plugins.** `home` (`p_home`; ids `hst_` setup, `hmc_` machine, `hgr_` grant, `hpr_` path rule, `hpc_` pairing code, `hup_` app update, `hdg_` diagnosis run; registers `hosting_verbs`), `idp` (`p_idp`; `idc_` client, `idg_` authorisation grant), `fleets` (`p_fleets`; `flt_` fleet, `fla_` assignment), providers `lan-mdns`, `lan-fake`, `issuer-local`. None depends on another plugin. H55 owns no catalog, backup engine, tunnel, rule engine or inference logic: it composes H22, H15, H47, H41 and H46 through their contracts. |
| 2 | **Home mode is a profile, not a build.** There is one `ever-one` binary and one image. `instance.profile = server (default) \| home` is an H35 instance setting; `home` is a named set of defaults written at install, each an ordinary setting the owner may change. `instance.profile.set server` is the whole way out: nothing is reinstalled and no data moves. |
| 3 | **What the profile sets:** `billing.mode = off` (H35 decision 20); `signup.policy = invite_only`; one workspace ("Home", `limits.workspaces_per_account = 1`) with project `home` and environment `production` created at claim; `plugins.dormant[]` (decision 4); H16 metric retention 24 h at 60 s and log retention 3 days or 1 GiB; one build at a time; `updates.auto = patch` in the window 03:00–05:00 local; the console opens on the home screen and its navigation shows Home, Apps, People, Machines, Backups, Settings, with the full console under "Advanced". |
| 4 | **Dormant plugins** (a host capability added to H35's `instance` settings): a plugin id in `plugins.dormant[]` keeps its migrations but mounts no route (`404 plugin_dormant`), registers no schedule, consumer, action or navigation entry, and its browser chunk is never requested. Waking it is removing the id; it applies at the next start. Dormant in the home profile: `payments-*`, `provisioner*`, `agent-runtime`, `cloud-*`, the pool scheduler (H26), `managed-k8s`, `machines`, `sandboxes`, `regions`, `hostnames`, `dispatch`, `tenant-host-*`, `k8s-cp-iac`, the VM, CI-runner and object-storage services (H31–H34) and per-tenant apps (H20). A boot test starts One with exactly this list. `autoscale` stays awake: sleeping apps are what lets twenty apps fit. |
| 5 | **Memory targets** (idle, no app, measured in CI on a 4-core 8 GiB reference VM; a regression above 10 % fails the job): `serve --with-worker` ≤ 350 MiB, Postgres ≤ 250 MiB (`shared_buffers = 128MB`, `max_connections = 40`, `work_mem = 4MB`), agent ≤ 60 MiB, edge ≤ 80 MiB; the set ≤ 800 MiB; cold start to a served console ≤ 45 s on SSD. **Postgres is bundled** (H35's compose service). There is no embedded database and no second engine: constitution VIII asks for the app plus Postgres, and VII bans a second database in tests. |
| 6 | **Minimum hardware.** Linux, native: 2 cores, 4 GiB RAM, 20 GiB free (control plane only: H35's 2 GiB). Windows and macOS: 4 cores, 8 GiB, 30 GiB free, hardware virtualisation on. Installing an app checks its `requirements` (H22) against **free** memory and disk and refuses with numbers. Templates with `home.sleep: allowed` get H38's idle stop (15 minutes) by default. |

### 3.2 Hosts per operating system

| # | Decision |
|---|---|
| 7 | **Linux (x86_64, aarch64; H04 decision 3's hosts): native.** H35's `single` mode with `--profile home`; the agent in its **binary** packaging (H04 decision 1), so Ever Fire can be added later without repackaging (H46 decision 6); Docker Engine or Podman. Nothing is lost. The desktop app is optional (`.deb`, `.rpm`, AppImage); a headless host uses `install.sh`. |
| 8 | **Windows 10 22H2+ and 11 (x86_64): a managed Linux environment** — a dedicated WSL 2 distribution `ever-one` imported from our signed root image (engine, agent, `ever-one`), provider `hostvm-wsl`. Lost, and said in setup: container workloads get no accelerator (accelerators belong to Fire on the host, which matches H46 decision 5); LAN traffic passes a host-side forwarder (the edge receives the client address by PROXY protocol v2); One starts at user sign-in unless "start with Windows" is granted (a startup task, one administrator prompt); the virtual disk only grows until `home.storage.compact` runs. Windows on Arm: not in v1. |
| 9 | **macOS 14+ on Apple silicon: a managed Linux microVM**, provider `hostvm-krun` wrapping libkrun (Apache-2.0, pinned to 1.x, linked through its C API behind the contract). Lost: the same accelerator and forwarder points; the VM shares only the data directory with the host; One starts at login (a launch agent), and "before login" needs an administrator approval. |
| 10 | **Everything else: mode `existing-engine`.** Intel Macs, a Windows PC without virtualisation rights, or a user who says "use the container engine I already run": One runs as H35's compose set on a Docker-API-compatible engine found on the machine. Lost: One does not control that engine's virtual machine, so start at boot, memory and LAN ports follow its settings (diagnosis says which). Supported, second choice, labelled as such. **Never:** the control plane as a native Windows or macOS process. The runtime, the edge and Postgres are Linux software and a second port of them is out. |
| 11 | **Contract `hostvm`** (T1, used by the desktop daemon, not by the server): `trait HostVm { probe() → VmSupport; ensure(VmSpec); start(); stop(grace); status() → VmStatus; exec(argv, stdin) → Output; forward(ports[]); resize(cpus, memory_mib, disk_gib); swap_root(image) ; rollback_root(); destroy(keep_data) }`, `VmSpec { cpus, memory_mib, data_dir, root_image { digest }, ports[] }`. Layout: an immutable, versioned root image (H35 `release.json` gains `vm_root { arch → digest }`) and a data disk with `/var/lib/ever-one`, engine data and Postgres. Default memory min(50 % of RAM, 8 GiB), at least 3 GiB; changing it restarts the VM (apps down ≤ 60 s, said first). |
| 12 | **What runs natively on every OS:** the desktop app and daemon, the local-name responder, the port forwarder, Ever Fire and H46's inference-only agent. On Windows and macOS one PC is therefore up to two servers (the VM with role `run`, the host with role `inference`), tied by the system label `ever.machine=<hmc id>` and shown as **one machine** on home pages. |
| 13 | **Apps run in containers or natively.** A template process has `delivery: image (default) \| binary { artefacts { arch → url, sha256 }, signature }`. `binary` processes run under a new H05 engine provider `process`: the agent fetches the artefact by digest, verifies it, and supervises it as a transient systemd unit under a per-app Unix user with cgroup limits, a private temporary directory, a read-only system view and the app's data directory; health checks, logs, restart policy and stop-first rollouts behave as for containers. Used for first-party Ever apps shipped as static binaries and for templates that declare it; everything else is a container. On Windows and macOS the unit runs inside the Linux environment. Needs the binary agent packaging. |
| 14 | **Storage.** One data directory, chosen in setup (`/var/lib/ever-one`, `%ProgramData%\EverOne`, `~/Library/Application Support/EverOne`); each app's volumes live under `<data>/apps/<service id>/`. Installs and updates are refused under 5 GiB free. Disk pooling, parity and network shares are **not** built: the host's own tools, or a catalog app. |

### 3.3 The desktop app and installer

| # | Decision |
|---|---|
| 15 | **`apps/desktop`** is a Tauri 2 shell (MIT/Apache-2.0; the stack Ever Fire uses for its desktop app) with a SolidJS setup window built from the console's kit and a Rust core `crates/desktop` that calls **the same `crates/installer` steps as `ever-one install`**. There is no second installer. Parts: the setup window; the tray; the daemon `ever-one-desktopd` (a Windows service, a launch agent, a systemd unit) that owns the Linux environment, port forwards, local names on the host, power signals and updates, and serves a local API on a named pipe or Unix socket readable by the installing user and administrators only. `ever-one desktop status\|start\|stop\|setup\|diagnose\|uninstall` drives the same API. |
| 16 | **The console is never embedded.** "Open Ever One" opens the default browser (no iframes; passkeys and password managers work). The setup window is the only screen the shell renders, because it runs before One exists. |
| 17 | **Tray.** States `starting`, `running`, `attention` (a diagnosis finding, an update that asks, an overdue backup, a pairing request), `updating`, `paused`, `stopped`. Menu: home screen, console, up to ten apps with state, pause or resume all apps, check for updates, diagnose, "sign in as owner", quit the tray (One keeps running) and "stop Ever One". |
| 18 | **Owner access without a mail server.** "Sign in as owner" asks the operating system to confirm the user (its user-presence or administrator prompt) and then prints H35's one-time sign-in link (decision 5 there, audited `instance.break_glass`). An unlocked owner session on the PC is owner access; setup says so in one sentence. |
| 19 | **Signed installers.** Windows: `.msi` and a bootstrap `.exe`, Authenticode-signed. macOS: `.dmg`, signed with a Developer ID and notarised. Linux: `.deb`, `.rpm`, AppImage with a minisign signature. `release.json` (H35 decision 7) gains `desktop[] { os, arch, url, sha256 }`. An unsigned build refuses to self-update. |
| 20 | **Updates: one manifest, one order.** Shell and daemon (Tauri's updater plugin, MIT/Apache-2.0, checking the signature against keys compiled in) → the root image (`swap_root`; the previous image is kept and `rollback_root` restores it when the environment does not answer in 120 s) → One (`instance.upgrade`, H35 decision 11, with its backup step) → agents. The channel is H35's `updates.channel`. Home default: patch releases install by themselves in the window and only on mains power; a minor release asks; an update that restarts the Linux environment states the expected downtime first. |
| 21 | **Uninstall.** `keep data` (default) removes programs, the daemon, the root image, trust-store entries and firewall rules, leaves the data directory and prints its path and the restore command. `remove everything` needs the machine name typed and first offers an instance backup (H15) and an export (H37). Ever Fire is never removed with One: the node is detached (H46 decision 10) unless "also remove Ever Fire" is ticked. Paired machines are revoked. |

### 3.4 The setup conversation

| # | Decision |
|---|---|
| 22 | **The conversation is a typed script.** `SetupPlan { name, data_dir, roles { run_apps, inference: yes\|no\|later }, reach: this_pc\|home_network\|outside, relay?, domain?, more_machines, backup, owner { display_name, email? }, updates }`. Every question has an id, a default, a flag and a key in `--answers <file.json>` (unattended; CI uses it). The plan is printed before anything changes; steps are journalled and resumable (H35 decision 3) and the finished plan is stored as `p_home.setups`. The same script runs in the setup window, in the terminal and at the claim link. |
| 23 | **Questions, in order:** `preflight` (no question: virtualisation, RAM, disk, ports 80 and 443, an existing engine, an existing Ever Fire, an existing One) → `name` ("Name this Ever One", default `ever`) → `roles` ("What should this machine do?": run apps ✓, run AI models ☐; both off = control plane only) → `reach` (this PC only; devices in my home ✓; also from outside) → `more` ("Add other PCs?", default no) → `backup` (an external disk, another PC, a bucket, later ✓) → `owner` (name and a passkey). |
| 24 | **"Does this machine also run AI models?" — H55 asks, H46 does.** `yes`: once One is ready, `inference.nodes.enable { server, risky_steps: ask, cache.mode: node-local }` (H46 decisions 5, 9, 54) and program `inference.node` installs Ever Fire through Fire's own headless installer. On Linux the local server gains the role; on Windows and macOS the daemon first installs the inference-only agent natively and enrols it with a pairing code that is approved automatically because the machine id matches. An existing Fire (`fire status --json` answers) is **adopted**, never reinstalled (H46 decision 8); setup words it "Use the Ever Fire already on this PC". `later` leaves a card on the home screen; installing an app with `needs: inference` offers it again. H55 passes nothing to Fire itself. |
| 25 | **Control plane only.** With both roles off no workload is placed on this machine; setup then requires `more` or ends with the card "Add a machine to run apps". |
| 26 | **Claim.** Setup ends by opening H35's claim link in the browser. In the home profile a **passkey** (H23) is a valid "working sign-in method" for the claim, with ten recovery codes shown once; no mail server is needed. Mail stays optional and is offered in Settings. |
| 27 | **Run again.** Settings → "Run setup again" (`ever-one desktop setup --reconfigure`) changes roles, reach and backup and never touches data. |

### 3.5 Boot, sleep, battery

| # | Decision |
|---|---|
| 28 | **Start at boot.** Linux: H35's systemd units. Windows and macOS: decisions 8–9. Apps start in dependency order under H05's restart policies; the home screen shows "starting (3 of 7)". |
| 29 | **Sleep and wake.** The daemon reports `suspending` and `resumed`; the agent sends an additive fact `power { source: mains\|battery, percent, resumed_at }`. On resume the program `home.resume` runs: 120 s of grace for health alerts and uptime checks; local names are published again; addresses are probed again and dynamic records updated; schedules missed during sleep run **once** each, and a missed backup runs when the last one is older than its interval. H02 deadlines do not count suspended time (additive: the worker subtracts the reported sleep). `power.keep_awake: never \| while_busy (default) \| always`: `while_busy` holds an OS wake lock during backups, updates, restores and model downloads. |
| 30 | **On battery.** `power.on_battery: defer (default) \| normal`. `defer`: no automatic update, scheduled backup, catalog sync or image pull; builds wait; the node's inference availability is `intermittent` (H46 decision 11); under 20 % new long programs wait with reason `on_battery`. Anything a person starts runs. |

### 3.6 Reachability without a public address

| # | Decision |
|---|---|
| 31 | **Four ways to reach an app,** offered in this order. (a) *This PC:* `http://<app>.localhost` and `http://localhost`, bound to loopback; browsers treat these as a secure context, so no certificate exists. (b) *Home network:* `https://<app>-<name>.local`, console `https://<name>.local`, by multicast DNS with certificates from the local authority (decision 33). (c) *Home network, public certificate:* `https://<app>.<name>.<zone>` where a DNS record holds the machine's **private** address and a wildcard certificate comes by DNS-01 (H06); the zone is the user's own domain with a DNS provider, or Ever's home zone (**Ever cloud only**); no device has to trust anything; it needs internet for DNS and fails behind routers that block private answers (diagnosis detects this). (d) *Outside:* a relay tunnel (decision 37). |
| 32 | **Local names.** Contract `lan` (T1): `trait LocalNames { publish(records[]); withdraw(names[]); list(); probe(name) → Free\|Taken }`; providers `lan-mdns` (a responder on `mdns-sd`, MIT/Apache-2.0, in the agent on Linux and in the daemon on Windows and macOS, driven by the additive agent command `lan.apply`) and `lan-fake`. Multicast DNS has no wildcard, so every app host is its own record and is a **single label** (`photos-ever.local`), which every resolver handles. A taken name gets the suffix `-2` and the change is shown. The responder also announces the service `_ever-one._tcp` so a second PC can find the installation when pairing. |
| 33 | **The local certificate authority** is provider `issuer-local` of H47's `issuer` contract, built on `rcgen` (MIT/Apache-2.0): a P-256 root made at setup, sealed with the instance seal keys, valid 10 years and **name-constrained** to `.local`, `.localhost`, `home.arpa` and private address ranges, so a stolen root cannot sign a public site. Leaves live 90 days and renew at two-thirds. |
| 34 | **How devices trust it.** (1) Setup adds the root to the host PC's trust store after one OS prompt; uninstall removes it. (2) `http://<name>.local/trust` (plain HTTP, read-only) serves the root, its SHA-256 fingerprint, a configuration profile for Apple devices and steps per OS; the home screen shows a QR code to it. (3) The honest limit, printed there: native mobile apps often ignore user-installed roots, so use (c) or (d) for those. HSTS is never sent on `.local` or `.localhost` hosts. |
| 35 | **Phones.** Every tile has "open on phone" (QR). The home screen and console are an installable web app (H25 decision 30) on (b), (c) and (d). |
| 36 | **No inbound port, ever by default.** Setup opens no router port and never speaks UPnP. The host firewall rule it adds admits 80 and 443 from private networks only (the "private" profile on Windows; H30's firewall automation with scope `lan` on Linux). `this_pc` binds loopback only. |
| 37 | **Outside, through a relay.** `home.reach.publish { app }` creates H47's ingress-tunnel object for that app's route (`tls: passthrough`: a relay we do not own sees server names only, H47 decision 31), a generated host (H06 decision 12) or a custom domain, and an H41 protection policy `{ methods: [sso], scope: all, exempt_paths: <template public paths> }` with `protection.required: true`, so a route is never public before a policy covers it. Publishing is **per app and off by default**. The relay is one of the installation's own nodes with a public address (`connectivity.relays.enable`: no service of ours) or Ever's relays (**Ever cloud only**: the installation is linked to an Ever account by a device grant; H47 decision 33's caps apply). The console is published only by `home.reach.console`, passkey sign-in only. An app with single sign-on also publishes the sign-in and `/v1/idp/*` paths, nothing else of the console. |
| 38 | **A public address of your own.** `home.reach.direct` is for a user who forwards a port by hand: One first asks a relay to probe the address from outside and refuses to write a public record when the probe fails. The agent reports address changes and `home.ddns` updates the records (TTL 60 s) of generated and provider-managed zones. |
| 39 | **Diagnosis.** `home.diagnose` (a program; `ever-one desktop diagnose` runs the host half while One is down) returns checks `{ id, state: ok\|warn\|fail, sentence, fix? }`: virtualisation and the Linux environment, engine, disk and inodes, memory pressure, clock, DNS over IPv4 and IPv6, internet, name conflicts, root trust on this PC, the firewall rule, ports in use, router rebinding protection, the relay link, an outside-in probe per published app, certificate expiry, backup age and destination, update state, Fire state, and every app. **"What is wrong" in plain words** maps H05's exit reasons and health results to sentences with one fix each: out of memory, port taken, image pull failed, a required variable missing, its database not ready, disk full, crash loop (with the last 20 log lines for operators), health check timing out. It registers its checks in H48's `doctor` through slot `DiagChecks`; findings raise H17 events and set the tray to `attention`. |

### 3.7 The app-store experience (on H22's catalog)

| # | Decision |
|---|---|
| 40 | **The store is H22's catalog** under the name "Apps": shelves "Fits this machine" (requirements met), categories, "Installed" and "Already on this machine" (containers and Compose projects found by H48's `imports.scan_node`; adopting is H48's flow). There is no second catalog and no second format. |
| 41 | **One click.** `home.apps.install { template, name? }` calls `catalog.deploy` into project `home`, environment `production`: inputs from defaults and generators (a template with a required input and no default opens a short form), host names by decision 31, needs resolved (decision 43), sign-on wired (§3.8), a tile, a backup policy (decision 48), an update policy (decision 46). A refusal is one plain sentence (memory, disk, architecture, or the licence acknowledgement of H22 decision 17). |
| 42 | **Template fields this spec adds to H22's format** (all optional): `home { tile { title, icon, path }, sleep: allowed\|never (never), checklist[] { id, text }, first_login { user, password: <generated ref> }, backup_exclude[], widgets[] }`, `platform { min, max }`, per-process `delivery` (decision 13), `needs[]` (decision 43) and `sso` (decision 51). The linter derives `one_click: true` when no required input lacks a default. |
| 43 | **The addon contract.** `needs[] { name, kind: database \| cache \| mail \| object-storage \| sso \| inference, engine?, min_version?, mode: auto (default) \| shared \| dedicated, optional }`. Expressions `${needs.<name>.<output>}` use fixed outputs per kind: database `url, host, port, name, user, password`; cache `url, host, port, password`; mail `smtp_host, smtp_port, smtp_user, smtp_password, from`; object-storage `endpoint, region, bucket, access_key, secret_key`; sso `issuer, discovery_url, client_id, client_secret`; inference `url, key`. Secrecy propagates as in H22 decision 2. |
| 44 | **Who provisions.** Slot `NeedProviders` in `crates/contracts/catalog`: the plugin that owns a kind registers a provider (H14's engines for `database` and `cache`, `appmail` or the installation's SMTP relay for `mail`, H34 or `blobs` for `object-storage`, `idp` for `sso`, `inference` for `inference`). `shared` = one system instance per environment and engine major (a resource labelled `ever.system=addons`, such as `addons-postgres-17`) with a database and role per app; `dedicated` = a new resource for the app; `auto` = shared in the home profile or when the target has under 16 GiB, else dedicated. A shared instance is backed up, upgraded and watched once; each app's database is also dumped on its own so one app can be restored alone. A missing provider leaves an `optional` need unset and refuses the others with the reason. H22's `databases[]` with `embedded` stays for templates without `needs`. |
| 45 | **Two tiers, shown honestly.** A template that uses `needs` and `sso` and passes the upgrade test carries the badge "Integrated"; the others are "Basic" (they bring their own database and get the login wall only). |
| 46 | **The update rule** (program `home.app_update`; `services.update` runs through it whenever a service holds data): (1) the candidate revision passed the catalog's boot and upgrade tests (H22 stages C5–C7) and its `platform` range admits this One; (2) a backup of the app's volumes and databases is taken and proven readable (H15) — **no backup, no update**; (3) the new revision is deployed by pinned digests; (4) the health gate and the template's `smoke[]` checks run; (5) on failure H10 rolls the release back **and**, if the new version started at least once, the pre-update backup is restored, so version and data return together; the revision is held (H49 decision 59) and reported once; (6) the pre-update backup is kept 7 days. Per app: `updates: auto (home default: minor, nightly window, mains power) \| notify \| pinned`, a level filter `patch \| minor \| major` (a major always asks) and `skip <version>`. Image-only resources follow H49's policy with the same defaults. |
| 47 | **A maintained catalog.** H22 decisions 19–22 give digests, the boot test and the updater's pull requests. H55 adds: the "Fits this machine" shelf lists only `verified` templates whose upgrade test passed from the previous revision; and `platform { min, max }` also stops a One upgrade that would strand an installed app (H35's `instance.upgrade` preflight asks slot `UpgradeChecks`; the owner sees which app blocks and may pin it). |
| 48 | **Backups, limits, data, removal.** Installing an app creates an H15 policy (daily; 7 daily and 4 weekly) for its volumes and databases minus `backup_exclude[]`; without a destination the tile says "not backed up". Sizes are presets Small, Medium, Large over the template's `resources`, or exact numbers. The app page shows where its data is and `home.apps.export` writes an H37 export plus the latest backup as one archive. Uninstall `keep data` (default: the resource is parked by H49's soft delete and a final backup kept 30 days) or `delete data` (typed name). The user's overrides survive updates as an overlay (H22 decision 8) shown as "your changes". |

### 3.8 One sign-on in front of every app

| # | Decision |
|---|---|
| 49 | **Plugin `idp` makes One an OpenID Connect provider for the apps it runs.** Issuer `https://<console host>/v1/idp` with discovery, JWKS, authorisation code with PKCE, token, userinfo, end-session and back-channel logout; ES256 keys sealed and rotated by the key code of H30's workload issuer, as a separate key set and issuer because the audiences differ. Signing in is One's own session (`auth`), so passkeys, team SSO and step-up apply. Claims: pairwise `sub`, `email`, `name`, `preferred_username`, `groups[]` (the user's H23 groups that hold a grant on the app) and `ever_role` (`admin` for the app's operators, else `user`). A user with no grant on the app gets `access_denied`. No consent screen for clients One created; a client added by hand (≤ 5 per workspace) shows one. |
| 50 | **One issuer URL.** `idp.issuer_host` is the console's primary host for the chosen reach; when it changes, clients are re-rendered and the affected apps redeployed in one program with a notice. |
| 51 | **Wiring at install.** A template's `sso { oidc { redirect_paths[], post_logout_paths[], scopes[], client_auth: basic\|post\|none, auto_provision }, wall { mode: off\|all\|paths, public_paths[], pass_bearer }, identity_header }`. `idp.clients.ensure` creates the client bound to the service, with redirect addresses = every host of the app × `redirect_paths` (kept in step when hosts change), stores the secret as an H09 secret on the service and exposes the values as `${needs.<sso need>.*}`. |
| 52 | **Apps without single sign-on get the login wall:** an H41 protection policy with `methods: [sso]`, the scope from `wall`, `exempt_paths` = `public_paths` (webhooks, public shares, health), `pass_bearer` for APIs and mobile clients, and `forward_identity` when `identity_header` is set (the edge strips client-sent copies). A template with neither block gets wall `all` in the home profile. A template may say `wall.mode: off` with a reason (a password manager): its tile reads "has its own sign-in". |
| 53 | **People.** Household or team users are One accounts with workspace role `guest` (H23 decision 3): they see the home screen and their apps, nothing else. **Grants** `p_home.grants (service, principal: user\|group, level: use\|operate)`; built-in groups `everyone` and `guests`. **Per-URL rules** `p_home.path_rules (service, path_prefix, audience: public\|everyone\|groups[])` compile into the app's protection policy (the blog is public, `/admin` is for one group). Invitations work without mail: a link and QR code; the invitee enrols a passkey. |
| 54 | **Roles for small setups** are H23 roles (H23 decision 30): `owner` and `member` (base roles; a member may install apps and sees every app), **`app-operator`** (a binding on one service: restart, logs, update, back up, restore and settings of that app; no host terminal, no other app, no people) and **`app-user`** (may open the app; what `use` grants). No second permission engine. |
| 55 | **The home screen** (`/home`): tiles of the apps a person may open (icon, title, state, asleep chip, open, open on phone), the post-install text and checklist for operators, first-login credentials shown to operators on request (audited), the plain-words problem when unhealthy. It is the landing page of `guest` accounts, an installable web app, and renders with the stream down ("as of 14:02"). Widgets are a later phase. |
| 56 | **Guest links.** `home.guest_links.create { app, hours: 24 (1–720), path_prefix? }` is an H41 share link (its decision 36): listed, revocable, audited. A public page that lists apps without sign-in exists as `home.launcher.public`, off by default. |

### 3.9 Backups and notifications

| # | Decision |
|---|---|
| 57 | **The backup wizard** `home.backup.setup` offers: an **external disk** (H15 destination provider `fs-mount` with a guard: a marker file `.ever-backup-<id>` must be present or the run fails `destination_absent` and writes nothing to the system disk); **another PC** (H15 destination `node-dir { server, path }`: the upload goes through that machine's agent, which writes under the path; the machine holds role `backup-store`); an **S3-compatible bucket** (H15's form). Then: the recovery key is shown and must be confirmed (H35 decision 15) → a first backup runs → a **restore test** (H15's proof) of the instance backup and the smallest app → the badge "protected". Until a destination outside the system disk exists a banner stays. |
| 58 | **Notifications to a phone with no account anywhere:** web push (`webpush`, H17; needs reach (b), (c) or (d) and the browser's push service), `ntfy` or `gotify` at a server the user names (which may be a catalog app on the same machine), email when SMTP is set. Home subscriptions by default: an app down for 5 minutes, an update failed, a backup failed or overdue, disk under 10 %, a pairing request, an approval waiting (a Fire step, H46 decision 9), a security event. One digest a day; quiet hours 22:00–07:00 except critical. |
| 59 | **Mobile.** The console's mobile layout (H25) and the installable home screen. There is no native mobile app (§8). |

### 3.10 More machines and device fleets

| # | Decision |
|---|---|
| 60 | **Pairing a second PC.** "Add a machine" → `home.pairing.create` returns an 8-character code and QR, valid 15 minutes, 5 attempts. On the second PC the desktop app (or `ever-one connect --pair <code>`) finds the installation by `_ever-one._tcp` or an address and exchanges the code for an H04 enrolment token; the server appears `pending_approval` with its facts and a six-word fingerprint shown on both screens; `home.pairing.approve` finishes H04's enrolment. It then asks that PC's roles: run apps, run AI models, store backups. |
| 61 | **Enrolment policy** (H04, additive): `compute.enrolment: open (default) \| approve (home default) \| closed`, and an identity lock: a server id's key is never replaced without `agent.reenroll`. An unapproved server receives no command and no secret. |
| 62 | **Several machines, no pool.** An app is placed on one machine (H03 placement); its routes are served by that machine's edge and its local names resolve to that machine. H26 pools stay dormant until the owner creates one. |
| 63 | **From one PC to "one PC and servers".** (1) A server far away enrols through a relay: `home.reach.agent_link` publishes only `/v1/compute/link` (mutual TLS) through the tunnel. (2) `instance.profile.set server` wakes the dormant plugins. (3) The control plane moves by H35's restore onto a server (decision 17 there); nodes reconnect when the public address is unchanged, else by `agent.reenroll`. CI runs the three steps. |
| 64 | **Device fleets (phase 4; the contract is fixed now).** Plugin `fleets`: `Fleet { id, name, selector (labels: a tag group is an H04 server group), app_set[] { template, revision policy, inputs }, rollout { wave_size, max_failed_pct, pause_seconds }, window? }` and `assignments (fleet, server, service, state: pending \| installing \| running \| failed \| offline_pending, revision, last_seen)`. Program `fleets.reconcile` (one per fleet, a child per device under an H02 semaphore) renders one service per device from the app set, rolls waves, retries failures and keeps `offline_pending` work for 30 days. |
| 65 | **Poll-only agents** (H04, additive, phase 4): link mode `poll { interval_seconds: 300 (60–86,400) }`: the agent checks in, receives a signed desired-state document and pending commands in the reply and holds no connection; interactive sessions (H18) open on demand only while a person works; reusable enrolment keys always use `approve`, with optional automatic approval rules by label claim and address range (off by default). |

### 3.11 Limits, events, meters

| # | Decision |
|---|---|
| 66 | **Events** (topic `home:<workspace>`; allow-listed fields `id, kind, app, machine, state, at`): `home.setup.completed`, `home.app.installed\|updated\|update_failed\|restored\|removed`, `home.reach.changed`, `home.pairing.requested\|approved\|rejected`, `home.diagnosis.finding`, `home.power.resumed\|on_battery`, `home.backup.unprotected`, `idp.client.changed`, `fleet.rollout.started\|wave\|finished`. **Audit:** every reach change, grant, path rule, guest link, pairing decision, credential reveal, root export and uninstall with data. |
| 67 | **Limits:** guest links 100 active; grants 2,000 and path rules 200 per workspace; one `idp` client per service plus 5 manual; fleets 50 and 5,000 devices per fleet. |
| 68 | **Meters: none.** The home profile runs with billing off. On an installation with billing on, H55 adds no meter; bytes through Ever's relays are H47's `EgressBytes` at cost (constitution III: time or cost, never a cut). |

### 3.12 Surfaces (constitution IX)

| # | Decision |
|---|---|
| 69 | **Actions:** `home.profile.get\|set`, `home.setup.get\|rerun`, `home.apps.install\|uninstall\|export\|resize\|set_updates`, `home.reach.get\|set\|publish\|unpublish\|console\|direct\|agent_link`, `home.trust.get`, `home.diagnose`, `home.grants.list\|set\|remove`, `home.path_rules.list\|set\|remove`, `home.guest_links.create\|list\|revoke`, `home.launcher.get`, `home.backup.setup`, `home.pairing.create\|approve\|reject`, `home.machines.list\|get`, `home.power.set`, `home.storage.compact`; `idp.clients.list\|get\|create\|rotate\|delete`, `idp.sessions.revoke`; `fleets.list\|get\|create\|update\|delete\|rollout\|pause\|assignments`. **REST** `/v1/home/…`, `/v1/idp/…` (the protocol endpoints are public, the management ones are not), `/v1/fleets/…`. **CLI** `ever-one home …`, `ever-one idp …`, `ever-one fleets …`, `ever-one desktop …` (host side). **MCP** tools per action. **Console:** Home, Apps, People, Machines, Backups, Settings → Reach and Power. |
| 70 | **Permissions:** `home:read`, `home:use` (open an app), `home:install`, `home:reach`, `home:manage`; `idp:read`, `idp:manage`; `fleets:read`, `fleets:manage`. `guest` holds `home:read` on the launcher only; `member` adds `home:install`; `home:reach` and `home:manage` are the owner's and admins'. |

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/home` | T4 | new: profile, setups, machines, grants, path rules, pairing, diagnosis, reach, launcher, backup wizard, `home.app_update`, `home.resume` |
| `crates/plugins/idp` | T4 | new: OpenID Connect provider, clients per service, `NeedProviders` entry `sso` |
| `crates/plugins/fleets` | T4 | new (phase 4): fleets, assignments, `fleets.reconcile` |
| `crates/contracts/lan`, `crates/plugins/lan-{mdns,fake}` | T1 / T4 | new: `LocalNames` |
| `crates/plugins/issuer-local` | T4 | new provider of `crates/contracts/issuer` (H47): the name-constrained local authority |
| `crates/contracts/catalog` | T1 | additive: `home`, `platform`, `delivery`, `needs[]`, `sso`; slots `NeedProviders`, `UpgradeChecks` |
| `crates/hostvm`, `crates/hostvm-{wsl,krun,fake}` | T2 | new: `HostVm` and providers (host side) |
| `crates/desktop`, `apps/desktop` | T2 / app | new: daemon, local API, tray, setup window, updater |
| `crates/installer` (H35) | T2 | `--profile home`, `setup` script, `--answers`, OS back ends, `desktop[]` and `vm_root` in the manifest |
| `crates/node-agent` (H04, H05) | T2 | commands `lan.apply`, fact `power`, engine provider `process`, link mode `poll`, enrolment `approve` |
| `packages/plugins/{home,idp,fleets}` | — | Home screen, Apps, People, Machines, Reach, Power, pairing, trust page; clients page; fleets pages |

## 5. Surfaces

See decisions 69–70. The home screen is the product for people who are not operators: it must be usable on a phone
at 360 px, with one primary action per tile and no jargon (a state is "running", "asleep", "updating", "needs
attention"). Every Reach option shows what it exposes and to whom before it is applied. "Or do it locally" lines
(constitution XIII) show the `ever-one home …` command beside each action.

## 6. Acceptance criteria

- **A-H55-1** The scripted setup (`--answers`) on `hostvm-fake` produces a claimed installation with profile `home`,
  one workspace, project `home` and the chosen roles; a re-run after a kill at each step resumes and ends equal.
- **A-H55-2** One boots green with the home dormant list; a dormant plugin's route answers `404 plugin_dormant`, its
  schedule never runs and its chunk is never requested; `instance.profile.set server` plus a restart wakes all.
- **A-H55-3** Idle memory and cold start meet decision 5 on the reference VM (CI job `home-footprint`).
- **A-H55-4** `HostVm` conformance passes on `hostvm-fake`, and nightly on `hostvm-wsl` (Windows runner) and
  `hostvm-krun` (macOS runner): ensure, start, forward, swap and rollback of the root image, destroy keeping data.
- **A-H55-5** Install tests per OS: the signed installer on Windows 11, macOS 14 and Ubuntu 24.04 reaches a served
  console; an unsigned or mis-signed update is refused (control: a signed one installs).
- **A-H55-6** Inference hand-over: `yes` calls `inference.nodes.enable` once with `risky_steps: ask`; an existing
  Fire is adopted (the fake counts zero installs); `later` leaves the card; `no` creates nothing.
- **A-H55-7** Local names: publishing, conflict suffixing and withdrawal on `lan-fake`; a real responder answers
  `<name>.local` and one app name on the Linux sandbox.
- **A-H55-8** `issuer-local` refuses to sign a public name (control: a `.local` name is signed); leaves renew at
  two-thirds; uninstall removes the root from the host store.
- **A-H55-9** With reach `this_pc`, nothing listens on a non-loopback address; with `home_network`, the firewall
  rule admits private ranges only; no UPnP packet is ever sent (packet capture in the sandbox).
- **A-H55-10** `home.reach.publish` creates the tunnel object and a protection policy in one transaction; an
  unauthenticated outside request gets the sign-in page and never reaches the app; a `public_paths` request does
  (control); unpublishing removes both.
- **A-H55-11** `home.reach.direct` writes no public record when the outside-in probe fails (control: it does when
  the probe passes); an address change updates records within 120 s.
- **A-H55-12** One-click install of a template with `needs: [database, sso]` creates a database and role in the
  shared instance, an `idp` client and the injected variables; the planted secret appears in no release
  configuration; a second app reuses the instance; `dedicated` creates its own.
- **A-H55-13** Update rule: no destination or a failed backup → no update; a failing new revision → previous release
  **and** pre-update data restored (the planted marker returns); the revision is held and one notice is sent.
- **A-H55-14** A One upgrade is blocked in preflight by an installed app whose `platform.max` is lower, naming it.
- **A-H55-15** `idp` passes the OpenID Connect conformance profile for the code flow with PKCE (discovery, JWKS,
  nonce, pairwise `sub`, back-channel logout); a user without a grant gets `access_denied`.
- **A-H55-16** The login wall: anonymous → sign-in; granted user → 200 with `X-Ever-Identity` when asked; a
  client-sent identity header is stripped; `pass_bearer` requests reach the app; path rules by group hold.
- **A-H55-17** A `guest` account sees only its granted tiles and no console route; an `app-operator` can restart and
  restore its app and nothing else (403 on a second app and on the host terminal).
- **A-H55-18** Diagnosis returns every check of decision 39 with a sentence; each cause in the plain-words table
  maps from an H05 fake exit reason to the expected sentence and fix.
- **A-H55-19** Sleep: after a simulated 9-hour suspend no alert fires, each missed schedule runs once, H02 deadlines
  are extended by the sleep; on battery with `defer` no automatic update or backup starts (control: on mains it does).
- **A-H55-20** Backup wizard: `fs-mount` without its marker fails `destination_absent` and writes nothing; the
  restore test runs before "protected" is shown; `node-dir` writes through the second machine's agent.
- **A-H55-21** Pairing: code → pending → approve → enrolled; five wrong codes lock; an unapproved server receives no
  command; the fingerprints match on both sides; a replaced key is refused without `agent.reenroll`.
- **A-H55-22** Process engine: a `binary` process runs as a unit under its own user with limits, restarts on
  failure, rolls out stop-first, and leaves no file outside its directories after uninstall with `delete data`.
- **A-H55-23** Uninstall `keep data` leaves the data directory intact and restorable on a fresh install; `remove
  everything` leaves no service, image, rule or trust entry (and never removes Ever Fire unless ticked).
- **A-H55-24** Every action of decision 69 is reachable from REST, CLI and MCP; the home screen renders with the
  stream down.
- **A-H55-25** (phase 4) A fleet of 200 fake devices receives one app set in waves; failed devices retry; offline
  devices are `offline_pending` and converge on return; poll-only agents hold no connection between check-ins.

## 8. Not in this spec

The catalog, its format and curation (H22; H55's fields are additions to it); backup engines and proofs (H15); tunnels
and relays (H47); the rule engine and share links (H41); installing and operating Ever Fire (H46); adopting running
containers (H48); image update policies for plain resources (H49); pools and meshes (H26); disk pooling, parity, network
shares and a files app (host tools or catalog apps); a device-level VPN for family members (a catalog app); UPnP; a
native mobile app and phone backup; an appliance operating-system image; virtual machines with a desktop in the browser
(H31); sandboxes on Windows and macOS PCs (H45, later); a mail server (H44's `appmail` with a relay); password sign-in.

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H55-1 | Windows and macOS: a managed Linux environment, the engine already present, or native processes | Managed environment (WSL 2 distribution; libkrun microVM on Apple silicon); `existing-engine` as the labelled second choice; native only for the shell, names, Fire and its agent. |
| Q-H55-2 | Home mode as a separate, smaller build | None: one binary; the profile is settings plus dormant plugins, so growing up is a settings change. |
| Q-H55-3 | Sign-in at home with no mail server | Passkeys, recovery codes and the tray's owner link; invitations by link and QR. No passwords. |
| Q-H55-4 | The setup's default reach | "Devices in my home" (local names and the local authority); outside access is per app and off. |
| Q-H55-5 | An Ever-run home zone and relays for self-hosted home installs | Built, **Ever cloud only**, off for self-hosted installs until Ever turns it on. |
| Q-H55-6 | Publishing the console itself outside | Only by an explicit action, passkey sign-in only; off by default. |
| Q-H55-7 | Shared or dedicated addon instances at home | Shared per engine major; a per-app dump keeps single-app restore. |
| Q-H55-8 | Default app update mode at home | Automatic for patch and minor at night on mains power, behind the backup rule; majors ask. |
| Q-H55-9 | The wall for apps that declare nothing | On by default in the home profile (`all`); the server profile keeps H41's defaults. |
| Q-H55-10 | Scope of `idp` | Installed apps only in v1 (plus 5 manual clients); it is not a general identity product. |
| Q-H55-11 | The process engine on Windows and macOS hosts | Inside the Linux environment; only Fire and our own shell run natively. |
| Q-H55-12 | Device fleets | Contract and tables are part of the first phases; the feature is built in phase 4, after the single-machine phases. |
| Q-H55-13 | Intel Macs and Windows on Arm | `existing-engine` only, and unsupported, respectively, in v1. |

## 10. Constitution check

I (plugins `home`, `idp`, `fleets`; contracts `lan`, `hostvm`, `issuer` each with a fake; dormant plugins keep "off
means no route, no bytes") ✓ · II (Tauri, libkrun, `mdns-sd`, `rcgen`: MIT or Apache-2.0; WSL 2 is an OS feature,
driven not linked) ✓ · III (apps and data stay exportable; uninstall keeps data; no meter; nothing phones home) ✓ ·
IV (home screen live and usable with the stream down) ✓ · V (footprint job; launcher budget) ✓ · VI ✓ · VII (install
test per OS, scripted setup e2e, controls on every refusal) ✓ · VIII (the app plus Postgres; every Ever service
optional and marked) ✓ · IX (decision 69) ✓ · XI (console kit in the setup window) ✓ · XII (losses per OS stated in
setup) ✓ · XIII (nothing a local `0` does is gated) ✓.

## 11. Additions to other specs

| Spec | What is added (additive, with defaults) |
|---|---|
| H22 | template fields `home`, `platform { min, max }`, process `delivery` (default `image`), `needs[]`, `sso`; slot `NeedProviders`; `${needs.*}` expressions; badge "Integrated"; lint derives `one_click`; `services.update` runs through `home.app_update` when the plugin is present |
| H35 | `instance.profile`; `plugins.dormant[]` and the host's dormant behaviour; `--profile home`, `--answers`; `release.json` keys `desktop[]`, `vm_root`; preflight slot `UpgradeChecks`; a passkey as a claim sign-in method in the home profile |
| H04 | command `lan.apply`; fact `power`; `compute.enrolment` with `approve` and the identity lock; role `backup-store`; link mode `poll` (phase 4) |
| H05 | engine provider `process` (systemd units for `binary` processes); the plain-words cause codes on exit reasons |
| H02 | deadlines exclude reported suspend time; schedules gain `catch_up: one` |
| H06, H47 | `issuer-local` as a certificate source; `.localhost` and `.local` hosts; relay publication of `/v1/compute/link` only; an outside-in probe verb on relays |
| H41 | policies written by `home` (wall, path rules by group, guest links) through `ProtectionPolicies` |
| H14, H34, H44, H46 | each registers a `NeedProviders` entry (`database`, `cache`, `object-storage`, `mail`, `inference`); shared system instances labelled `ever.system=addons` |
| H15 | destinations `fs-mount` (with the marker guard) and `node-dir`; a per-app logical dump inside a shared instance |
| H23 | roles `app-operator` and `app-user`; `guest` lands on the home screen |
| H17, H25 | home default subscriptions; the Home navigation set and the launcher as the installable start page |
| H46 | `inference.nodes.enable` accepts a host server that shares `ever.machine` with the local node |
| H48 | slot `DiagChecks` on `doctor`; "Already on this machine" calls `imports.scan_node` |
