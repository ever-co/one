# Spec H42: Framework output contract — a build writes one directory, and One serves every framework the way it serves Ever Zero

**Parents:** [H11](../032-builds-registry/spec.md) (strategies, the detector, the builder image),
[H39](../060-edge-cache-static-assets/spec.md) (asset sets, prerender entries, cache, skew, images),
[H43](../064-functions/spec.md) (units, bundles, the runtime), [H21](../042-zero-on-compute/spec.md) (kind `zero-site`,
the `hosting` adapter), [H01](../022-resource-model/spec.md), [H44](../065-bindings-app-primitives/spec.md), H48
(local emulation); the H42 row of the [README](../hosting/README.md).

---

## 1. What this adds

Without H42, One runs a framework app only as a container, and it knows Ever Zero through one build command. H42 defines
**the one thing One reads after a build**: a versioned directory that names static files, functions, a server process,
prerendered pages, schedules and edge behaviour. Ever Zero writes it natively; an adapter writes it for other
frameworks; a framework with no adapter still deploys as a server process. One never reads framework source.

| Piece | Where |
|---|---|
| **The build-output directory, version 1**: layout, file formats, JSON Schemas | `crates/contracts/frameworks` (T1: types, schemas); reader `crates/formats::build_output` (T2, H37's crate) |
| **Plugin `frameworks`**: kind `site`, output records, the preset registry, detection, compatibility dates | `crates/plugins/frameworks` (`p_frameworks`) |
| **Build strategy `framework`** and the artefact step that turns an output into artefacts | `builds` (an addition to H11); preset data in `crates/build-detect::presets` |
| **One compile function** from an output record to workload parts, used by `site` and `zero-site` | `crates/contracts/frameworks::compile` |
| **Adapters**: a server-toolkit preset, an adapter for the most used React framework, a development-server plugin | `packages/adapters/{nitro,next,vite}`; optional helper `packages/sdk/one-output` |
| **Compatibility dates**: the registry of dated flags | `crates/contracts/frameworks::compat` |
| **The conformance kit** | `ever-one output validate|inspect|test`; fixtures in `crates/formats/fixtures/output` |

## 2. User scenarios

1. **A third-party framework with no configuration (P1).** A repository with Nuxt is connected: One
   shows "Nuxt, build output, functions + assets", builds it, and the site answers with assets from the edge and its
   server code in a function that sleeps. *Test:* fixture repository; fakes, then `node-sandbox`.
2. **An Ever Zero app (P1).** `0 build` writes the directory; prebaked pages are served with the process
   stopped; a content push revalidates one page by tag within a second (H39). *Test:* a Zero fixture output.
3. **The most used React framework with real regeneration (P1).** A Next.js app deploys as a server process with its
   static files, 300 prerendered pages, tag revalidation shared by two replicas, and images from the edge.
4. **No adapter (P1).** A Django repository deploys as a server process; `staticfiles/` is lifted into the asset store.
5. **Static only (P1).** A Vite single-page app: no process exists; deep links answer `index.html`.
6. **Built elsewhere (P2).** CI runs the build and `ever-one deploy --prebuilt` uploads the directory.
7. **A framework author proves an adapter (P2).** `ever-one output test` runs the kit against a local One and
   prints one line per scenario.
8. **A compatibility date moves (P2).** The console lists the three behaviour changes between the app's date and the
   newest one; the owner previews, then applies; a rollback restores the old date.

## 3. Decisions

### 3.1 Ownership and end states

1. **A new plugin `frameworks`** (id free; ids `out_` output record, `fwp_` custom preset; no `token_prefixes`)
   registers kind **`site`**: a web app whose release is made from a framework build. It depends on no plugin: it
   builds through `BuildPrograms` (H11), deploys through `DeployRequests` (H10) and meets H39 and H43 in the workload.
2. **Every build ends in one of three states**, chosen by the preset and overridable with `output`:

   | End state | What exists after the build | Runs as |
   |---|---|---|
   | (a) `server` | a start command and a port (H11's detector), plus lifted assets when the preset names them | a process (H05) |
   | (b) `build-output` | the directory of §3.2 | assets (H39) + functions (H43) and/or one server process + metadata |
   | (c) `static` | a directory of files | an asset set only; no process |

   `output: auto` (default) takes (b) when the build wrote the directory, else the preset's state. (a) and (c) need
   nothing from the framework; (b) is what unlocks functions, regeneration and skew protection.
3. **One resource, one release.** An output becomes one immutable release of one `site` (or `zero-site`) resource,
   so every part switches together: static files → an H39 asset set; function entries → H43 units; the server entry →
   an image and a process (H05); routes → H06 routes plus the release's dispatch table; schedules → H43 triggers or
   H19 jobs; prerender, cache, skew and image metadata → H39's workload fields; blobs → H44 release generations.
   Stores an output writes blobs into are separate resources (H44); nothing else creates a resource.

### 3.2 The build-output directory, version 1

4. **Location and form.** `<build root>/.ever/output/v1/`. Files only: no SDK, no call to One during the build.
   The version is in the path, so an adapter may write `v1` and a later `v2` side by side and One reads the highest
   it supports. JSON files are UTF-8, validated against schemas published in the docs and embedded in the binary
   (`$id` `https://one-docs.ever.co/schemas/output/v1/<file>.json`). An unknown key is a warning, a wrong type an error
   with its JSON pointer. Keys starting `x-` are extensions and are kept untouched.

   ```text
   .ever/output/v1/
     config.json                 required: version, routes, redirects, headers, static, images, schedules, skew, cache, compatibility
     build.json                  required: framework, adapter, build id, variables read at build time
     static/                     files served at their path; may hold _headers and _redirects (H39 decision 26)
     functions/<name>.func/      function.json + ES modules (one H43 unit each)
     server/                     server.json + the files of one long-running process
     prerender/index.ndjson      one prerendered page per line; bodies under blobs/_render/
     blobs/<store>/data/<key>    release-scoped blobs (H44 decision 20); optional blobs/<store>/meta/<key>.json
   ```

5. **`config.json`** (`"version": 1` is the only required key; every list defaults to empty):

   | Key | Holds |
   |---|---|
   | `compatibility_date`, `compatibility_flags[]` | decisions 30–31; passed to H43 for every unit |
   | `routes[]` | the dispatch table (decision 6) |
   | `redirects[]`, `headers[]` | `{ from, to, status, force }` and `{ for, set, remove }` in H39's rule model, applied after the user's files |
   | `static` | `{ html, trailing_slash, not_found, compute_first[], immutable[] }` (H39 decision 25; `immutable[]` are path globs of content-hashed files) |
   | `images` | `{ widths[], qualities[], formats[], remote[], local[], minimum_ttl, allow_svg, aliases[] }` (H39 decision 31) |
   | `schedules[]` | `{ name, cron, timezone, function | path, in_previews }` in H19's grammar |
   | `skew` | `{ enabled, window_seconds, patterns[], cookie, sources[] }` (H39 decisions 28–30) |
   | `cache` | `{ default: <route cache options>, stable_id }` (H39 decisions 4–9) |
   | `bindings[]` | bindings the output's code expects (`CACHE`, `ASSETS`, stores), checked at release (H44 decision 6) |

6. **The dispatch table.** After H39's asset lookup, the first matching entry of `routes[]` picks the origin:
   `{ match: { path, methods?, has?[], missing?[] }, to: { function } | { server: true } | { static: "/file" } |
   { status }, headers?, cache? }`. `path` uses the pattern language of H39's rule files (literal segments, `:name`,
   a final `*`); `has` and `missing` test `header`, `cookie`, `query` or `host` by key and optional value (at most 8
   per route). No regular expressions in version 1. Order of a request: H06's rules → user and framework redirects →
   a static file → `routes[]` → `static.not_found`. At most 2,048 routes. `middleware` is a reserved key (code before
   routing is H40's); version 1 adapters run middleware inside their function or server.
7. **Function entries.** `function.json`: `{ entry, bundle: false | true, routes?[], handlers?[], limits?, flags?[],
   bindings?[], egress?, triggers? { queues[], schedules[] }, background? }` — H43's unit spec, one to one; the
   directory name is the unit name; its own `routes[]` are appended to the dispatch table after `config.json`'s. `bundle: false` (default) means the modules are final and H43's bundler does not run; H43's check mode
   and limits apply either way (H43 decisions 5, 24).
8. **The server entry.** `server.json`: `{ command[], port, health { path, startup_seconds }, runtime: node | bun |
   deno | binary, version, env {}, state_dirs[], siblings[] { name, command[], port, health }, termination_grace_seconds }`.
   H11 packs `server/` into an image from the preset's base image (pinned by digest, non-root) with the explicit
   Dockerfile kept on the build (H11 decision 9's eject applies). `siblings[]` and `state_dirs[]` are H21 decision 6's
   processes and volumes, stated by the build instead of derived by One.
9. **Prerendered pages.** Each line of `index.ndjson`: `{ path, body, status, headers {}, revalidate: <seconds> |
   false, tags[], group?, allow_query[], key[]?, origin: { function } | { server: true }, resume? }` — H39 decision 18's
   entry; `body` is a key in `blobs/_render/`. `resume` is H39 decision 21's later phase. At most 100,000 entries by
   default (quota `frameworks.prerender_entries`).
10. **Blobs.** `blobs/<store>/data/**` is uploaded into the release's generation of `<store>`: `_render` (the system
    store, created on first use) or a `blob-store` resource with `scope: release` in the environment; an unknown
    store fails the release naming it.
11. **`build.json`:** `{ framework { name, version }, adapter { name, version }, contract: 1, build_id, created_at,
    env { inlined[], required[] }, findings[] }`. `env.inlined[]` names variables whose values the build wrote into
    files: a promote (H10) to an environment where one of them differs is refused with "rebuild needed", naming it.
12. **Who wins.** Resource spec (`serve`, `cache`, `skew`, `images`, `schedules`) > the user's `_headers` and
    `_redirects` > the framework's `config.json`. Lists append in that order; single values take the first set.
13. **Limits** (validation errors, not truncation): `config.json` ≤ 1 MiB; 2,048 routes; H39's rule limits; 50
    function entries (H43); 100 schedules; one server entry; totals by H39's and H43's size limits.

### 3.3 From a build to a release

14. **Strategy `framework`** (additive to H11): `install` → `build` (the preset's commands; decision 16's variables;
    the adapter injected, decision 26) → **detect** (`.ever/output/v<N>/config.json`, highest supported `N`) →
    **validate** (schema, then cross-checks: every `to` and `origin` exists, every `body` is present, patterns parse) →
    **artefacts**, all under the build's own grant: `static/` through H39's upload protocol; each function entry as an
    H43 bundle; `server/` as an image; `blobs/` staged per store. The result is an **output record** (`out_…`: the
    normalised `config.json`, the asset set, artefact digests, counts, findings) named by the build. No directory and
    end state (a) or (c): H11's `detect` or `static` strategy runs with the preset's values, and lifted assets go to
    H39. The fingerprint (H11 decision 18) adds the preset id and version and the adapter version.
15. **Compile.** `frameworks::compile(output record, resource spec, capabilities) → WorkloadParts` is the only code
    that maps an output to a workload: `assets`, `functions[]`, `processes[]`, `routes[]`, `dispatch[]` (a new
    additive workload field), `prerenders`, `images`, `skew`, `Route.cache`, triggers, jobs and `compat`. Kinds `site`
    and `zero-site` both call it. Where a target lacks a capability the parts degrade as H39 decision 36 says, and
    the fallback process of H39 decision 22 also evaluates the dispatch table; functions on a target without
    `functions` fail placement by name (H43), with the hint `output: server`.
16. **The environment contract.** Reserved, set by One: at build and run time `EVER_ONE=1`, `EVER_ONE_ENV`,
    `EVER_ONE_URL`, `EVER_ONE_BUILD`, `EVER_ONE_GIT_SHA`, `EVER_ONE_GIT_REF`, `EVER_ONE_REF_KEY`, `EVER_ONE_OUTPUT`
    (the requested end state), `EVER_ONE_SKEW_PROTECTION`; at run time also `EVER_ONE_RELEASE_ID`. At build time each
    is also copied under the preset's public prefix (for example `PUBLIC_EVER_ONE_ENV`) so a framework can inline it.
17. **Prebuilt outputs.** `ever-one deploy --prebuilt [dir]` validates locally, runs the same artefact step from the
    caller's machine with a deploy token and creates the output record (`frameworks.outputs.create`); the pipeline
    continues at `release`. Architecture-specific files must match the target; the record states the build host.

### 3.4 Presets and detection

18. **The registry is data.** A preset is a JSON document: `{ id, name, kind: site | app, detectors { every[], some[] },
    supersedes[], confidence: strong | weak, commands { install, build, dev }, output_dir, end_state, adapter { name,
    inject }, server { command, port, health, base_image }, static { dir, not_found, immutable[], trailing_slash },
    lift_assets[] { dir, url_prefix, immutable }, env_prefix, generated_env[], cache_dirs[], min_version }`. Built-in
    presets are files in `crates/build-detect/presets/`, versioned with One; an installation may add or override
    presets (`frameworks.presets.*`, `frameworks:manage`). Adding a framework is a data change.
19. **Detection.** A detector item is `{ path, match_package?, match_content? }`: a file exists, a dependency is in
    the package manifest, or a pattern matches the file. `every` must all hold, `some` at least one. They run over
    H11's file-tree abstraction (a checkout, a local folder, or H08's tree for the console's import screen).
    `supersedes` resolves overlaps (a meta-framework wins over its bundler); `weak` matches are offered, never
    chosen. A `Dockerfile` still suggests `dockerfile`, a Compose file `stack` (H11 decision 8); `ever.yml` selects
    preset `zero`. The result is shown before the first build and stored on the resource (`build.framework`), so a
    later build never re-detects.
20. **Presets in version 1** (each with a fixture repository):

    | Presets | End state | How |
    |---|---|---|
    | `zero` (Ever Zero) | build-output | native (decisions 22–25) |
    | `nuxt`, `tanstack-start`, `solid-start`, `analog`, `nitro`, `h3` | build-output | the Nitro preset (decision 27); `output: server` falls back to its Node entry |
    | `nextjs` (≥ 16.2) | build-output with a server entry | the adapter (decision 28); older versions: `server` from standalone output with `/_next/static` lifted |
    | `sveltekit`, `astro`, `remix`, `react-router`, `qwik-city`, `angular` | `server` or `static`, by the adapter the repository already uses | start command from the framework's Node adapter; client directory lifted, hashed paths immutable |
    | `vite`, `docusaurus`, `vitepress`, `gatsby`, `eleventy`, `hugo`, `jekyll`, `zola`, `html` | static | output directory; `not_found: spa` for single-page apps, else `page` |
    | `rails`, `django`, `laravel`, `phoenix`, `express`, `nestjs`, `fastify`, `hono`, `fastapi`, `flask` (kind `app`) | server | H11's detector; `lift_assets` for the framework's compiled-asset directory |

21. **No adapter is never a refusal.** A framework without a preset is built by H11's language detector as a
    process. Kind `app` gains an optional `build.assets[] { dir, url_prefix, immutable }` so any container can lift a
    directory of its build into H39; the process keeps a copy, so targets without `assets` lose nothing.

### 3.5 Ever Zero as the first-class producer

22. **Zero's concepts map to the contract with no configuration:**

    | Zero has | In the output | One does |
    |---|---|---|
    | Tier 0: a prebaked head per route | a prerender entry: `revalidate: false`, tags `data:<key>`, key part `accept` | serves it with the process stopped; regenerates on a tag purge |
    | Tier 1: cached renders (exact level) | responses with `Ever-CDN-Cache-Control`, `Ever-Cache-Tag` and `Ever-Vary` on audience and visitor class | caches per release at the edge |
    | Tier 1 semantic level, Tier 2 template-fill | compute; Zero's cache driver `ever-one` on the `cache` binding (a `vector` binding when declared) | node store and `_render` (H39 decision 19) |
    | Tier 3: synthesis, streamed | compute; `no-store` | streams unbuffered; never caches |
    | the compute bundle | `functions/site.func` when it is the dependency-free handler, else `server/` | an H43 unit or a process; either sleeps (H38) |
    | agent surfaces (`/api`, `/llms.txt`, descriptors) | prerender entries keyed by `accept` | serves them at the edge |
    | agent runtimes (`native`, `opengap`, `flue`, `eve`) | `server.json` `state_dirs[]`, `siblings[]`; `x-zero { layout }` | H21 decision 6's processes and volumes |
    | previews per ref | the same output | a scope, host and sleep policy per ref (H12, H21, H38); schedules off |
    | `ever.yml` `schedule`, `channels[].cadence` | `schedules[]` | H43 triggers or H19 jobs |
    | `ever.yml` `env`, `environments` | `build.json` `env.required[]` | checks every name resolves before the build (H09) |
    | `ever.yml` `deploy.cache`, `sandbox`, `runner` | not in the output | sets `EVER_CACHE_DRIVER=ever-one`; H21, H30 and H45 unchanged |
    | the revalidate receiver | kept in the bundle | `cache.purge` by tag or path first, then the receiver (H21 decision 19) |

23. **What One gives a Zero app because it knows the framework** (Zero emits → One does): (1) prebaked heads →
    no process on the hot path; (2) tags per page → a content push (H08 `source.changed`, classified by
    `crates/watch`) purges exactly the pages it touched, and structural pushes rebuild; (3) `x-ever-tier` on responses
    → the tier mix and cost per route in the console, edge hits counted as `static`; (4) the build id on asset URLs
    and navigations → skew pins; (5) immutable releases → promote and rollback as a pointer change with no restart;
    (6) a readiness route and a start budget → scale to zero with a bounded wake; (7) `prebake.reproducibleKey` →
    the build is skipped when the key exists; (8) the route list → One passes last week's requests per route into the
    build as a file for the traffic-aware prebake (nothing is committed to the data repo); (9) declared secret names
    → refused before the build when one is missing; (10) `schedules[]` → jobs with history instead of an in-process
    timer.
24. **What must change in Zero** (requirements on `ever-co/zero`; that repository is not edited by this spec):

    | # | Requirement | Fixes |
    |---|---|---|
    | Z1 | `0 build` renders real Tier-0 heads through the render pipeline; a placeholder is a build error unless `--allow-placeholder` | 19 §C.5: heads are placeholders |
    | Z2 | the deployed bundle mounts the request-time pipeline (Tiers 1–3, channels, the revalidate receiver) and answers `GET /__ever/ready` | 19 §C.5: no pipeline in the bundle |
    | Z3 | `0 build` writes `.ever/output/v1/` (static, prerender index with route, TTL, tags and audiences, `functions/` or `server/`, schedules, `build.json`) and names it in `--json` | no manifest writer |
    | Z4 | responses carry cache and tag headers and `x-ever-tier`; agent surfaces are emitted in every bake mode | nothing emitted for cache; surfaces dropped |
    | Z5 | real version ids; `EVER_ONE_BUILD` stamped on asset URLs and navigation requests | build-time constants |
    | Z6 | a cache driver `ever-one` over the `cache` binding with a local fallback | per-pod fs cache |
    | Z7 | Zero's CI runs `ever-one output validate` and the kit on a fixture site | drift between the two repositories |

    **Until Z1–Z3 ship**, One detects the placeholder marker in a render and sets condition `PlaceholderHeads` on the
    release and the deployment (shown on every surface); a `200` alone does not count as a working Zero deployment.
25. **During the transition `hosting` keeps working.** H21 owns the `zero-site` kind and the `zero-runtime` adapters.
    H42 adds two things: `hosting.deploy`'s `record_render` step reads `.ever/output/v1/` from the render when it is
    there and creates an output record; `zero-site`'s compile calls decision 15's function. A render without the
    directory, and every site on a `zero-runtime` target (no `assets`, `cache` or `functions` capability), is served by
    its pod, unchanged.

### 3.6 Adapters we ship

26. **Packaging.** Adapters are packages in the One repository (`packages/adapters/*`, Apache-2.0, permissive
    dependencies only, published as `@ever-one/adapter-*`). The builder image carries the pinned versions under
    `/opt/ever/adapters/` and the preset's `inject` rule selects one through the framework's own environment variable
    or configuration hook, so a repository needs no change; a repository that installs an adapter itself keeps its
    version. An adapter writes the directory and nothing else.
27. **The Nitro preset** (`@ever-one/adapter-nitro`; one preset serves every framework built on that server toolkit):
    a fetch-handler entry for H43's runtime (`functions/server.func`, Node compatibility flag set), the public
    directory as `static/` with the toolkit's hashed build directory immutable, route rules → `routes[].cache`,
    `redirects[]`, `headers[]` and prerender entries (`isr`, `swr`, `prerender`), scheduled tasks → `schedules[]`, and
    a storage driver that mounts the `cache` binding (and declared `kv` and `blob` bindings). With
    `EVER_ONE_OUTPUT=server` it writes `server/` from the toolkit's Node entry instead.
28. **The Next.js adapter** (`@ever-one/adapter-next`) uses the framework's public deployment-adapter API (selected by
    `NEXT_ADAPTER_PATH`) and its standalone output. `modifyConfig` sets standalone output, the deployment id (the
    build id), the cache handlers below and no in-memory cache; `onBuildComplete` writes `static/` (hashed files
    immutable), `server/` (the traced standalone tree), the prerender index (path, initial revalidate, group, allowed
    query, tags, status and headers), `images` with alias `/_next/image`, and `skew.sources` for the framework's own
    query parameter and header. The preset generates the framework's server-functions key once per resource
    (`generated_env`, H09) so replicas and rebuilds share it. The five back-end slots:

    | Slot | Mapped to |
    |---|---|
    | incremental cache | `cache.get|set` with `durable: true` → `_render`, per release (H39 decision 19) |
    | tag cache | `cache.tagState`, `cache.revalidateTag` → One's purge sequence |
    | revalidation queue | `cache.revalidate({ path })` → the node's regeneration queue; time-based entries regenerate at the edge |
    | image optimiser | H39's endpoint through the alias; the built-in optimiser remains the fallback on targets without `images` |
    | asset resolver | the asset set; `ASSETS.fetch` for server-side reads of public files |

    Middleware runs inside the server process; partial prerendering waits for H39's later phase. On a target with
    none of H39's capabilities the same output runs as a plain process with local caches: slower, never broken.
29. **The development-server plugin** (`@ever-one/vite-plugin`) runs a framework's server environment in the
    production function runtime during development, through the bundler's environment API, so development and
    production execute the same code path. **The seam with H48:** H42 defines `DevRuntime { start(config) → { fetch,
    reload(modules), dispose } }` and the plugin that drives it; H48's `ever-one dev` implements it (the runtime
    binary, simulators for every binding, remote bindings, the tunnel). Without H48 the plugin starts the runtime
    named by `EVER_ONE_RUNTIME_BIN` with no bindings.

### 3.7 Compatibility dates

30. **The rule.** An app pins a date (`YYYY-MM-DD`). Every behaviour change of the function runtime (H43 decision 13),
    of One's binding APIs (H44 decision 12), of how this contract is read and of H39's defaults for that app ships as
    a **dated flag** `{ name, enable_date, description }` in one registry. Code asks `compat.enabled(flag, date,
    flags)`: on from its date, or earlier by naming the flag, or off after it by naming `no_<flag>`. A fix that
    changes no documented behaviour needs no flag.
31. **Where it is stored and the default.** `compatibility_date` and `compatibility_flags[]` are in the resource spec
    (kinds `site`, `zero-site`, `function`; a build output's `config.json` supplies them when the spec has none) and in
    every release (`Workload.compat`), so a rollback restores them. A new resource gets the installation's newest
    date (`compat_latest`, a constant of the One release) at creation and keeps it.
32. **Rolling out a new date.** A One release adds flags and raises `compat_latest`; nodes report `compat_max`
    through H43's probe and a release dated beyond a node's maximum is refused there by name. Nothing moves an
    existing app: changing the date is an edit of the spec, shown as the list of flags between the two dates, applied
    as a normal release (preview first). A date more than three years old sets `CompatDateOld`; a gate is removed only
    in a major version after 12 months' notice (H17 event `frameworks.compat_ending`).

### 3.8 Conformance, versioning, deprecation

33. **The kit is public and runs offline or against a local One.** `ever-one output validate <dir>` (schemas and
    cross-checks), `inspect` (what One would create: assets, units, routes, prerender entries, schedules) and `test
    <dir> --against <url>` (deploys with `--prebuilt` to a self-hosted or sandbox One and runs K1 static file and
    types, K2 immutable and revalidated cache-control, K3 not-found modes, K4 redirects and headers, K5 function
    route, K6 streaming without buffering, K7 prerender served with the origin stopped, K8 time-based regeneration,
    K9 tag revalidation within 1 s, K10 skew pin, K11 image endpoint, K12 a schedule fires, K13 rollback serves the
    old pages, K14 a date gate). A fixture declares which scenarios apply in `x-kit` of `build.json`. The fixtures
    and the schemas are Apache-2.0 so a framework's own CI can run them.
34. **Versioning.** Version 1 grows additively only: new optional keys and files. A breaking change is `v2` in its
    own directory. One reads the newest version and the one before it for at least 24 months after the newer ships;
    reading an old version logs a build warning and, in its last 6 months, raises `frameworks.contract_ending`.

### 3.9 Surfaces (constitution IX)

35. **Actions:** `frameworks.presets.list|get|create|update|delete`, `frameworks.detect { source | tree }`,
    `frameworks.outputs.list|get|validate|create`, `frameworks.compat.list|diff`; kind `site` uses H01's `resources.*`.
    **REST** `/v1/frameworks/presets[/{id}]`, `/detect`, `/outputs[/{id}[/validate]]`, `/compat[/diff]`. **CLI:**
    `ever-one frameworks list|detect [path]`, `ever-one output validate|inspect|test`, `ever-one deploy --prebuilt`,
    `ever-one compat list|diff <from> <to>`. **MCP** tools for each. **Permissions:** `frameworks:read`,
    `frameworks:write` (outputs), `frameworks:manage` (presets). **Topic** `frameworks:<workspace>` (`output.recorded`:
    `id, resource_id, build_id, end_state, functions, assets, prerenders`). **H17 events:** `frameworks.compat_ending`,
    `frameworks.contract_ending`, `frameworks.placeholder_heads`.
36. **Console** (`packages/plugins/frameworks`): the import screen shows the detected framework, commands, end state
    and what will run where, each editable; a **Build output** tab per release (routes, functions, the server entry,
    prerender entries with revalidate and tags, schedules, image policy, findings); a Compatibility card (date, flags,
    the diff to the newest date, "Preview with the new date").

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/frameworks` | T1 | new: output types and schemas, `OutputRecord`, `compile`, `Preset`, `Detector`, `compat` registry, slots `Presets`, `BuildOutputs` |
| `crates/formats` (H37) | T2 | module `build_output`: reader, validator, cross-checks, fixtures (created with this module if H37 has not created the crate) |
| `crates/build-detect` (H11) | T2 | `presets/*.json`, the predicate evaluator, `BuildPlan { preset, end_state, output_dir, adapter }` |
| `crates/contracts/deploy` | T1 | `Workload.dispatch[]`, `Workload.compat`; a route may have no origin when the workload has `assets` |
| `crates/plugins/frameworks` | T4 | new: kind `site`, `p_frameworks`, actions, routes, topic, consumers |
| `crates/plugins/builds` and the builder image | T4 | strategy `framework`, the artefact step, `/opt/ever/adapters/` |
| `crates/plugins/hosting`, `resources`, `apps` | T4 | `record_render` reads the directory; kind `app` `build.assets[]`; manifest v2 `sites[]` |
| `crates/edge-cache` (H39) | T2 | evaluates `dispatch[]` after the asset lookup |
| `crates/server` | T5 | `ever-one output …`, `deploy --prebuilt`, `frameworks …`, `compat …` |
| `packages/adapters/{nitro,next,vite}`, `packages/sdk/one-output` | — | the three adapters; schema-generated types and a writer helper |
| `packages/plugins/frameworks` | — | the console pieces of decision 36 |

## 5. Surfaces

See decisions 35 and 36. Every page shows the equivalent CLI command; the import screen works from H08's tree
without cloning.

## 6. Acceptance criteria

- **A-H42-1** Additive: resources and workloads without the new fields validate and hash as before; H11's `detect`,
  `static` and `dockerfile` strategies produce byte-identical results for their existing fixtures.
- **A-H42-2** The schemas accept the 30 valid fixture outputs and reject 60 invalid ones, each with the expected
  JSON pointer; unknown keys warn; `x-` keys survive a read and write.
- **A-H42-3** Cross-checks: a route to a missing function, a prerender `body` that is absent, a blob for an unknown
  store, 2,049 routes and a second server entry each fail the build with a named error.
- **A-H42-4** A fixture output with static files, two functions, a prerender index, blobs and two schedules becomes
  one release whose workload has every part; a failed artefact step leaves no release and the serving one untouched.
- **A-H42-5** Dispatch: the order of decision 6 holds on a fixture with one case per step; `has` and `missing`
  conditions select as written; the same table gives the same answers through H39's fallback process.
- **A-H42-6** `compile` is deterministic (same record and spec → same workload hash) and the precedence of decision
  12 holds for each key (three-layer fixtures).
- **A-H42-7** Detection: each preset of decision 20 is chosen for its fixture repository; `supersedes` and `weak`
  behave as written (a bundler-only repository is the control); detection from H08's tree equals detection on disk.
- **A-H42-8** Scenario 1 (Nuxt fixture) and one more Nitro-based fixture deploy with no file added to the repository;
  server code runs in an H43 unit; `output: server` runs the same app as a process.
- **A-H42-9** Scenario 3: the Next.js fixture's prerendered pages are served with the process stopped; `revalidateTag`
  in one replica is seen by the other within 1 s; a time-based page regenerates; `/_next/image` is answered by H39;
  the server-functions key is equal across replicas and across two builds.
- **A-H42-10** Scenarios 4 and 5: lifted assets are served by H39 and by the process on a target without `assets`;
  the static site has zero processes and its deep links answer.
- **A-H42-11** A Zero fixture output (per Z3) maps as decision 22's table: every row has a test; a render with the
  placeholder marker sets `PlaceholderHeads` (a real head is the control).
- **A-H42-12** A Zero render without the directory, and every site on a `zero-runtime` target, produce the same
  objects and answers as before (H21's suites unchanged).
- **A-H42-13** `build.json` `env.inlined[]`: a promote where an inlined variable differs is refused naming it; equal
  values promote without a rebuild.
- **A-H42-14** The reserved variables of decision 16 are present at build and run time with their prefixed copies;
  none can be overridden by a user variable.
- **A-H42-15** Scenario 6: a prebuilt output deploys from a machine without the repository; an output built for
  another architecture is refused by name.
- **A-H42-16** Compatibility: `enabled` follows date, opt-in and opt-out for a generated flag set; a release dated
  beyond a node's maximum is refused there; a date change creates a release and a rollback restores the old date;
  a new resource gets `compat_latest`.
- **A-H42-17** The kit: K1–K14 pass for the fixtures on a sandbox One; each scenario fails on a fixture built to
  break it; `validate` and `inspect` run with no network.
- **A-H42-18** The development plugin serves a request through the production runtime and reloads a changed module
  (with the fake `DevRuntime` and with the real runtime binary).
- **A-H42-19** Adapter packages and their dependency trees pass the licence gate; the builder image holds exactly
  the pinned versions; a repository's own adapter version wins.
- **A-H42-20** Every action answers on REST, CLI and MCP; the import screen detects without cloning.

## 8. Not in this spec

The cache, asset store, regeneration, skew and image mechanics (H39); the function runtime, bundles and limits
(H43); bindings, stores and the app-side SDK (H44); code before routing, splits and release URLs (H40); `ever-one
dev`, simulators, remote bindings and importers of other platforms' project files (H48); the language detector and
Dockerfile generation (H11); Zero's layout tiers and the `zero-runtime` adapters (H21); several services or daemons
in one output; regular-expression routes; adapters beyond the three of §3.6 (each is a later package against the
same contract); changing `ever-co/zero`.

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H42-1 | Where the directory lives, and its version | `.ever/output/v1/`, the version in the path; One reads the newest and the one before. |
| Q-H42-2 | A kind of its own, or `app` with more fields | Kind `site` for framework builds; `app` only gains lifted assets. |
| Q-H42-3 | Regular expressions in routes | None in version 1: `:name` and a final `*`; adapters translate or keep routing in their function. |
| Q-H42-4 | What the Next.js adapter runs in | A process from standalone output. |
| Q-H42-5 | Where adapters come from | Injected from the builder image; a repository's own version wins. |
| Q-H42-6 | The key that pins a client | The build id (known at build time); H39 maps it to the newest retained release. |
| Q-H42-7 | Default compatibility date | The installation's newest at creation; never moved automatically. |
| Q-H42-8 | How long an old contract version is read | 24 months after the next one ships. |
| Q-H42-9 | Zero builds without this contract (Z1–Z3) | Served through Zero's own render path; `PlaceholderHeads` says so; fixtures stand in for tests. |
| Q-H42-10 | Traffic roll-ups and a Zero data repo | One never commits them: it passes them into the build as a file. |
| Q-H42-11 | Schedules that name a path on a server process | An H19 job of mode `request` (§11); functions use H43 triggers. |
| Q-H42-12 | Adapters for SvelteKit, Astro and others | Not in version 1: they deploy as a process or static with lifted assets. |

## 10. Constitution check

I (one plugin; presets, outputs and dates behind contracts; the `DevRuntime` and builders have fakes; no sibling
edge) ✓ · II (adapters and their dependencies MIT or Apache-2.0, gated; frameworks are build inputs, never linked) ✓ ·
III (an output's files go to the project's storage and registry, never to One's database; the output record holds
names, digests and counts; nothing is committed to a data repo) ✓ · IV (`output.recorded` through the outbox) ✓ · V
(detection ≤ 200 ms on a 10,000-file tree; validation of a 100,000-entry index ≤ 5 s) ✓ · VI ✓ · VII (the kit; a
breaking fixture per scenario) ✓ · VIII (every end state works on one server; (a) and (c) need no adapter) ✓ · IX
(decision 35) ✓ · X (H11's strategies and `hosting` keep working) ✓ · XII (`PlaceholderHeads`; findings on every
build) ✓ · XIII (D-H0; Zero stays Git-first; `0 build` remains the only Zero build command) ✓.

## 11. Additions to other specs

| Spec | What is added (additive, default = unchanged behaviour) |
|---|---|
| H01 | `Workload.dispatch[]`, `Workload.compat`; a route without an origin is valid when the workload has `assets`; manifest v2 `sites[]` |
| H09 | the reserved `EVER_ONE_*` variables and their prefixed build-time copies; `generated_env` from a preset |
| H10 | promote refuses a differing inlined variable ("rebuild needed"); the pipeline's `build` step may be replaced by a prebuilt output record |
| H11 | strategy `framework`; the artefact step; presets in `crates/build-detect`; adapters and the runtime's check binary in the builder image; preset `cache_dirs[]` as cache mounts |
| H19 | job mode `request` (one HTTP request to a process port of the resource) for path schedules |
| H21 | `record_render` reads the directory; `zero-site` compiles through `frameworks::compile`; `PlaceholderHeads` |
| H37 | `crates/formats::build_output`; H48's importers map other platforms' project files onto presets |
| H39 | the cache service evaluates `dispatch[]` after the asset lookup; its fallback process does the same |
| H43 | Its build-output reader interface is `BuildOutputs`; units come from any kind's `Workload.functions[]`; `compat_max` gates by the registry |
| H44 | `bindings[]` of an output are resolved like a spec's; `blobs/` staging per store; binding APIs gate changes through `compat` |
| H48 | implements `DevRuntime`; `ever-one dev` reads presets for the dev command |
