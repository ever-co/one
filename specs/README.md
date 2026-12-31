# Ever One: specifications

Ever One is spec-first (constitution principle VI): every feature goes spec → plan → code, and the maintainers approve
the spec before its build begins. The constitution is
[`.specify/memory/constitution.md`](../.specify/memory/constitution.md).

| Spec | Title |
|---|---|
| [001-platform](001-platform/spec.md) | The Ever One platform (one-app.ever.co / one-api.ever.co): one Rust + SolidJS stack, its binding rules, architecture and design system |
| [002-projects-assistant](002-projects-assistant/spec.md) | Projects, the registry, the watch and the assistant |
| [003-operational-surfaces](003-operational-surfaces/spec.md) | Operational surfaces and hosting (console, deployments, logs, secrets, domains) |
| [004-commerce](004-commerce/spec.md) | Billing, plans, payments |
| [005-breadth](005-breadth/spec.md) | Breadth (more providers per contract) |
| [006-agents-ops](006-agents-ops/spec.md) | Agents and operations (MCP, tasks, CLI) |
| [007-hardening](007-hardening/spec.md) | Hardening and the security walkthrough |
| [008-console-v2](008-console-v2/spec.md) | Console v2 primitives (R65, R66) |
| [009-ever-auth-adapter](009-ever-auth-adapter/spec.md) | The `EverAuthAdapter` every `0` uses: whoami and the person's GitHub token (R21, R109) |
| [010-plugin-db-roles](010-plugin-db-roles/spec.md) | Per-plugin database roles |
| [011-workspace-sso](011-workspace-sso/spec.md) | Enterprise SSO per workspace (R24) |
| [012-runner-relay-previews](012-runner-relay-previews/spec.md) | Runner readiness, relay log frames, per-ref previews (R60, R102, R151) |
| [013-d18-time-billing](013-d18-time-billing/spec.md) | Time billing for builders and BYO control planes (D18) |
| [014-ever-one-platform-api](014-ever-one-platform-api/spec.md) | Ever One platform plugins (provisioner and its backends, agent runtime, inference gateway) and the platform API contract: `instance-proto`, `platform-fake`, one conformance suite |
| [015-agent-machines-v0](015-agent-machines-v0/spec.md) | Agent machines v0: the base image `ever-agent-base` (Packer, Hetzner + Proxmox) and the Hetzner / Proxmox provisioner backends, machines v0, the export gate, the static target policy file, `ever-one provision`, Tailscale ACL templates |
| [016-agent-runtime-v0](016-agent-runtime-v0/spec.md) | Agent runtime v0: `ever-instance-agent` — enrollment (with the re-enroll hardening), link and task loop, meter and diary, secrets and the model relay, the `ever` MCP server, operator sessions, and the adapter contract with Claude Code (CLI + Agent SDK), Codex, OpenHands and OpenClaw (gated); Runtime API fakes |
| [017-inference-gateway-v0](017-inference-gateway-v0/spec.md) | Inference gateway v0: the instance-facing data plane (Anthropic + OpenAI wire, mTLS + per-instance `etlp_` tokens), registration with the policy intersection, budgets per working hour and spend caps, usage logging, the hourly cost feed and the signed usage statement at cost per model provider, kill switches; a fake model provider |
| [018-provisioner-v1](018-provisioner-v1/spec.md) | Provisioner v1: identity issuance (`:issue-identity` with the Instance CA, the OpenBao role and volume key, a single-use Tailscale key), `machine.ready` and batch readiness, hibernate and resume (volume kept), hibernate after 72 h, recovery that adopts a created server, the reconciler, cost accrual, the cost report and the signed cost statement |
| [019-export-before-destroy](019-export-before-destroy/spec.md) | Export before destroy on every backend: the export format (tar → zstd → age), exports with presigned multipart uploads and Ever One's own full verification, the real export gate, customer and restore hand-over by re-encryption, legal hold, the signed wipe and Ever One's own retention; the runtime's export and restore commands |
| [020-image-pipeline-v1](020-image-pipeline-v1/spec.md) | Image pipeline v1: every image format of the provisioning specification (§4.1) from one script set (the OCI image for gVisor sandbox pods, qcow2, the KubeVirt containerDisk), signed builds on a schedule and on each runtime release, the image catalogue with promotion rules, acceptance before an image is selectable, drift and unsupported-image detection, `image.gc` |
| [021-container-apps](021-container-apps/spec.md) | Ever One Apps: external products hosted as Apps (the example: Acme Shop), each described by an app manifest (`ever-app.json`, JSON Schema in `contracts/`); the `apps` plugin (the schema and the cross-checks, the public catalogue `GET /v1/apps`, staff reads and registration with `admin:apps`); the render into the layout of the fleet's GitOps repository and `ever-one apps validate \| render \| schema`; Acme Shop's manifest and its committed render |
| [022-resource-model](022-resource-model/spec.md) | H01: The resource model — projects, environments, resources, releases, and App manifest v2 |
| [023-durable-programs](023-durable-programs/spec.md) | H02: Durable programs — state machines that survive every restart |
| [024-compute-targets](024-compute-targets/spec.md) | H03: Compute targets — the workload seam, the target registry, placement, conformance |
| [025-node-agent](025-node-agent/spec.md) | H04: The node agent — any Linux server becomes an Ever One node |
| [026-node-runtime](026-node-runtime/spec.md) | H05: The node runtime — running workloads on a server |
| [027-edge-domains-tls](027-edge-domains-tls/spec.md) | H06: Edge, domains and TLS — traffic reaches every workload, securely |
| [028-kubernetes-targets](028-kubernetes-targets/spec.md) | H07: Kubernetes targets — attach clusters, apply or GitOps, one render |
| [029-sources](029-sources/spec.md) | H08: Sources — Git repositories, images and uploads as the origin of every resource |
| [030-config-secrets](030-config-secrets/spec.md) | H09: Configuration and secrets — scoped variables, references, generated values, secrets by reference |
| [031-releases-deployments](031-releases-deployments/spec.md) | H10: Releases and deployments — triggers, queue, release commands, health-gated rollout, rollback, promote |
| [032-builds-registry](032-builds-registry/spec.md) | H11: Builds and registry — from source to a signed image, on builders that are never the fleet's |
| [033-preview-environments](033-preview-environments/spec.md) | H12: Preview environments — a full copy of the app for every pull request, safely |
| [034-volumes-storage](034-volumes-storage/spec.md) | H13: Volumes and storage — persistent data for every workload, on nodes and on Kubernetes |
| [035-managed-databases](035-managed-databases/spec.md) | H14: Managed databases — engines, roles, exposure, pooling, upgrades, and the licence policy |
| [036-backups-restore](036-backups-restore/spec.md) | H15: Backups and restore — proven backups of databases, volumes and One itself |
| [037-observability](037-observability/spec.md) | H16: Observability — logs, metrics, dashboards, alerts, uptime checks, events |
| [038-notifications](038-notifications/spec.md) | H17: Notifications — channels, the hosting event catalogue, routing, digests and quiet hours |
| [039-terminal-files](039-terminal-files/spec.md) | H18: Terminal and files — shells into containers, pods and nodes; a file browser; port forwarding |
| [040-jobs](040-jobs/spec.md) | H19: Jobs — scheduled and one-off commands in a resource's image and configuration |
| [041-per-tenant-apps](041-per-tenant-apps/spec.md) | H20: Per-tenant apps — one App, run globally or as one isolated instance per tenant |
| [042-zero-on-compute](042-zero-on-compute/spec.md) | H21: Zero on compute — Ever Zero sites as a resource kind on the general runtime |
| [043-service-catalog](043-service-catalog/spec.md) | H22: Service catalog — one-click open-source services from a curated, boot-tested catalog |
| [044-access-control](044-access-control/spec.md) | H23: Access control — scoped roles, conditions, protected environments, deploy tokens, audit |
| [045-billing-quotas](045-billing-quotas/spec.md) | H24: Billing and quotas for hosting — meters by time, spans, rate card, quotas, spend caps, the usage page |
| [046-console-ux](046-console-ux/spec.md) | H25: Console UX for hosting — information architecture, project canvas, resource pages, onboarding, live status |
| [047-node-pools](047-node-pools/spec.md) | H26: Node pools — many servers scheduled as one target |
| [048-cloud-providers](048-cloud-providers/spec.md) | H27: Cloud providers — servers created through provider APIs become nodes |
| [049-managed-kubernetes](049-managed-kubernetes/spec.md) | H28: Managed Kubernetes — clusters built on provisioned machines |
| [050-postgres-ha-pitr](050-postgres-ha-pitr/spec.md) | H29: PostgreSQL high availability, point-in-time recovery, read replicas and forks |
| [051-security-isolation](051-security-isolation/spec.md) | H30: Security and isolation — trust domains, isolation levels, host hardening, scanning, signing |
| [052-virtual-machines](052-virtual-machines/spec.md) | H31: Virtual machines — bare-metal VM hosts, the VMM, the allocator, VM lifecycle |
| [053-networks-storage](053-networks-storage/spec.md) | H32: Networks and block storage — encrypted volumes, snapshots, private networks, firewalls, load balancers, public addresses |
| [054-ci-runners](054-ci-runners/spec.md) | H33: CI runners — ephemeral GitHub Actions and GitLab CI runners on Ever capacity, billed by the minute |
| [055-object-storage-kms](055-object-storage-kms/spec.md) | H34: Object storage and KMS — S3-compatible buckets and a key management service |
| [056-self-host](056-self-host/spec.md) | H35: Self-host — one command to a running Ever One, upgrades, its own backup, air-gapped installs |
| [057-programmability](057-programmability/spec.md) | H36: Programmability — every hosting action on every surface, events out, SDKs, CLI, infrastructure as code, MCP |
| [058-import-export](058-import-export/spec.md) | H37: Import and export — bring any app in, take everything out, move between installations |
| [059-autoscaling-scale-to-zero](059-autoscaling-scale-to-zero/spec.md) | H38: Autoscaling and scale to zero — one policy scales any workload on any target, and an idle one sleeps until the next request wakes it |
| [060-edge-cache-static-assets](060-edge-cache-static-assets/spec.md) | H39: Edge cache, static assets and images — a deploy needs no purge, an asset never wakes compute, and a page regenerates by tag within a second |
| [061-traffic-management](061-traffic-management/spec.md) | H40: Traffic management — two releases can serve at once, and every request reaches the right one |
| [062-edge-security](062-edge-security/spec.md) | H41: Edge security — one rule engine in front of every app, safe defaults, and private deployments that automation can still reach |
| [063-framework-output-contract](063-framework-output-contract/spec.md) | H42: Framework output contract — a build writes one directory, and One serves every framework the way it serves Ever Zero |
| [064-functions](064-functions/spec.md) | H43: Functions — a handler that starts in milliseconds, costs nothing idle and holds no connection string |
| [065-bindings-app-primitives](065-bindings-app-primitives/spec.md) | H44: Bindings and app primitives — code gets typed handles to stores, queues and workflows, never a connection string |
| [066-sandboxes](066-sandboxes/spec.md) | H45: Sandboxes — an isolated computer by API for agents and untrusted code, which reaches only the hosts you allow and never holds your secrets |
| [067-inference-fleet](067-inference-fleet/spec.md) | H46: Inference fleet — any machine becomes an inference node through Ever Fire, and one endpoint serves its models from the whole fleet |
| [068-connectivity](068-connectivity/spec.md) | H47: Connectivity — fixed outbound addresses, private paths to other networks, public entry for nodes without an address, and customers' hostnames by the tens of thousands |
| [069-developer-experience](069-developer-experience/spec.md) | H48: Developer experience — the production runtime on the laptop, the project as a file with plan and apply, staged edits, deploy before sign-up, and docs an agent can read |
| [070-environments-release-flows](070-environments-release-flows/spec.md) | H49: Environments and release flows — a child environment with its parent's sanitised data, previews under control, releases as a graph with gates, and nothing deleted for good by accident |
| [071-cloud-resources-customer-clusters](071-cloud-resources-customer-clusters/spec.md) | H50: Cloud resources and customer-cloud clusters — One creates what it does not run, in the customer's own cloud account, with a plan before every change and nothing hidden |
| [072-platform-for-platforms](072-platform-for-platforms/spec.md) | H51: Platform for platforms — a vendor runs its customers' code on One: namespaces of tenant functions, a dispatcher that picks the tenant, limits per tenant, and every outbound call under the vendor's control |
| [073-ai-operator-agent-access](073-ai-operator-agent-access/spec.md) | H52: AI operator and agent access — a failure explains itself with the lines that prove it, and AI agents use One through a read-only-by-default door where every change is planned, approved by a person and audited |
| [074-marketplace](074-marketplace/spec.md) | H53: Marketplace — partner add-ons on one invoice, paid template authors, domains, mail, support and uptime commitments, and a compliance mode |
| [075-observability-for-apps](075-observability-for-apps/spec.md) | H54: Observability for apps — streams to any backend, traces and grouped errors, web analytics, a safe data browser, explainable builds and costs |
| [076-single-machine-home-mode](076-single-machine-home-mode/spec.md) | H55: Single-machine and home mode — Ever One installed on one PC or home server from a desktop installer, running apps and AI models on that machine, reachable at home without a public address |
| [077-regions-global-placement](077-regions-global-placement/spec.md) | H56: Regions and global placement — one resource in several regions, visitors sent to the nearest healthy one, data kept where it may live |
| [078-collaboration](078-collaboration/spec.md) | H57: Collaboration — comment on a preview where the problem is, share it safely, sign it off, and read one feed of what happened |
| [079-microvm-machines](079-microvm-machines/spec.md) | H58: MicroVM machines — an image runs as its own small virtual machine that starts in well under a second, sleeps to a snapshot and wakes from it |
| [080-discovery-adoption](080-discovery-adoption/spec.md) | H59: Discovery and adoption in place — connect anything that already runs, see what is there, and manage it without changing it |
| [081-connected-accounts-importers](081-connected-accounts-importers/spec.md) | H60: Connected accounts and importers — connect an account you already have, see what it holds, and bring it under Ever One |
| [082-operations-workflows](082-operations-workflows/spec.md) | H61: Operations workflows — deploy, back up, check, roll back, on a push, a schedule or an incident |
| [083-git-deploy-flow](083-git-deploy-flow/spec.md) | H62: One-flow Git deploy — from a repository to a running app in one flow (detect → plan → create → follow), the same on every surface |
| [088-app-gateway](088-app-gateway/spec.md) | H67: App gateway — one front door in front of a workspace's apps, in the customer's own place, that signs people in and lets nobody else reach an app |
| [089-app-document-release](089-app-document-release/spec.md) | H68: App document and release — one file describes an app, one package runs for everybody, one order of steps brings it live |
| [090-app-services](090-app-services/spec.md) | H69 app services and the shared approval record |
| [092-create-develop-apps](092-create-develop-apps/spec.md) | H71 local creation, editing and workspace sessions |

Each feature folder holds `spec.md` (what and why) and, for most features, `plan.md` (how, in phases).
Some add files where a spec needs them: `rules.md`, `design.md` and `residency.txt` (spec 001), `security.md` and
`threat-model.md` (spec 007), `data-model.md` and `quickstart.md` (spec 021), `contracts/` (specs 021, 022, 088 and 089).

Specs cite two numbered lists of spec 001: rules by id (`R34`), defined in
[`001-platform/rules.md`](001-platform/rules.md), and decisions D1–D21, defined in §7 of
[`001-platform/spec.md`](001-platform/spec.md). A hosting spec's own decisions are cited as "decision N" (within the
spec) or "Hnn decision N".

[`ever-one-platform/`](ever-one-platform/README.md) holds the Ever One platform specifications that specs
014–020 build from: provisioning, the instance agent and the inference gateway.

[`hosting/`](hosting/README.md) holds the overview of the hosting specs (spec 022 onward, numbered H01, H02, …:
the conventions they share and what each one owns) and the
[target architecture](hosting/01-target-architecture.md) they build on.
