# S6. App package, release and catalogue entry

One build runs for every customer, on every target that supports its form. The package is what moves between the two products, a
registry, a desktop computer and a cloud account.

Status: stable.

## 1. The package

An OCI artifact in any ordinary registry, so storage, access and copying already exist.

| Part | Media type | Content |
|---|---|---|
| Configuration | `application/vnd.ever.app.v1+json` | name, version, form, App spec hash, source commit, build facts, sizes |
| App spec | `application/vnd.ever.app.spec.v2+yaml` | the checked document (S1) |
| Worker code | `application/vnd.ever.app.worker.v1.tar` | modules after the build |
| Static files | `application/vnd.ever.app.assets.v1.tar` | with a list of paths, sizes, hashes, types |
| Migrations | `application/vnd.ever.app.migrations.v1.tar` | ordered, each with a hash |
| Tools | `application/vnd.ever.app.tools.v1+json` | the tool list with hashes |
| Container image | a normal image, linked by digest | only for `form: container` |
| Attached | SBOM, licence notices, provenance, signature | refer to the package by digest |

**Who signs.** A workspace accepts packages signed by the product's builder, by the workspace's own key, or by authors it listed;
unsigned ones only on this computer in development, and for the package of a pull request from a fork: never signed, its digest
taken from the build run the product confirmed, usable only for a preview with withheld rights. A catalogue entry lists the accepted signers, because the two products sign with
different keys. The signed thing is the package; the bytes uploaded after filling marks are different, and their hash goes to the ledger.

**One format, so that both packers reach one digest.** The archives are **not compressed**, because two compression libraries give
different bytes: `ustar`, entries sorted by the bytes of their path, time 0, owner 0, mode 0644, no directory entries; JSON in
one form: keys in the order of their UTF-16 code units, numbers and text as ECMAScript writes them (RFC 8785), no spare space; a whole number beyond
9,007,199,254,740,991 and more than 64 levels are refused. The bytes of an entry's head: numbers are octal digits with leading zeros and end with a zero byte, the
checksum has six digits, a zero byte and a space, owner names are empty, both device numbers are zero; the archive ends with two zero blocks and nothing after
them. A path of at most 100 bytes stands whole in the name. A longer one has at most 255 bytes and is split at the last `/` that leaves a name of at most 100 and a prefix of at most
155 bytes; a path that cannot be split so is refused (`path_too_long`); no extension entry is written. Worker code in a package is ASCII. The last bundling writes it so
(an option of the bundler; for a framework without that option, such as Next.js 16 with such bytes in 9 of 122 server files of a small app, the adapter's last
bundling writes them as escapes); a packer never rewrites code, it refuses a worker file with another byte (`not_ascii`); this holds for every file of the worker code except WebAssembly modules, which begin with their four fixed bytes. For the edge cloud, server code of more than 10 MiB is packed as a module of its own that the worker loads with the first
request; the last bundling does not join it and does not keep the names of functions (a large web interface then starts many times faster). Reason for ASCII: a few characters outside Latin-1 make
the runtime keep the whole text of the code with two bytes per character. Facts about the making (packer name and version, place, start, end) stand in the provenance, never in the
configuration, because the configuration is part of the digest. The tool list is made by the one shared builder and written as sorted JSON. Signatures use P-256 over the digest. The release is named by its
digest; a version name is only a label.

**Several forms of one app** (`runtime.alternatives`): one package per form and an OCI index over them. A release names the one it runs.

**The configuration** has these fields and no others; a reader refuses a field it does not know, so a new one needs a new media type: `name`, `version`, `form`, `spec` (digest of the document), `commit`
(left out for a folder), `build { strategy, adapter, repeatable, cleared: [{ digest, reason }] }`, `marks: [{ name, file, context }]`, `worker { files, bytes }`, `assets { bytes, files: [{ path, size, digest, type }] }`,
`migrations { bytes, files: [{ path, size, digest, phase }] }`, `image` (digest). An empty list is left out. Digests are written as `sha256:` and 64 digits.
- **Parts by form:** `worker` needs code and has no image; `static` needs static files and has neither code nor image; `container` needs the image and has neither code nor static files. Order in the manifest: document, code,
  static files, migrations, tools. The image stands in the configuration only, because a registry looks for every part named in a manifest among its stored files.
- **Type of a static file:** by one table in the shared package, from the ending of the path; an unknown ending is `application/octet-stream`.
- **Migrations:** the path starts with the name of the need, `db/0001_init.sql`.
- **Index over several forms:** the annotation `co.ever.app.form` names the form of each package. Each form stands once, in the order of preference, and all have the same name, version, commit and document.

**A reader trusts no archive.** Before it writes a byte a reader refuses an absolute path, a path with `..`, a link, a device or any entry that is not a
file, a path that is there twice or differs only in letter case or Unicode form (as of Unicode 17 in both languages, whatever the runtime knows; a path with a character that version does not assign is refused), a file that is also a folder of another path, and another number of bytes or entries than the
configuration states (`package_unsafe`). Refused in a path as well, because some system cannot store it or reads it as something else: a backslash, `< > : " | ? *`,
control characters (also U+007F to U+009F), a segment that ends with a dot or a space, the folder of Git (`.git`, `git~1`), and the device names of Windows (`con`, `prn`, `aux`, `nul`, `com1` to `com9`, `lpt1` to `lpt9`, the same with `¹ ² ³`, `conin$`, `conout$`)
with any ending and in any letter case. It refuses every archive and every JSON file that is not exactly in the one form above: writing it again must give the same bytes. This
covers extension entries, a key that is there twice and everything else two programs could read differently. It writes only below a new empty folder.

**What a framework makes new at every build** (a build id, keys) is named in the framework entry. The id comes from the commit. A key is replaced by a
mark and filled per installation. A package with a place that is not named is marked `not reproducible` and is not offered to a catalogue. Examples:
- **A key that also changes code** (Next.js: the key of server actions salts the ids of the actions) is given at build, derived from the commit, and is then replaced by a
  mark like any key. That value is public, because a public repository's commit id is public. It is only a salt of the build, never a secret. It makes such ids the same in
  every build of a commit, which is the price of one digest; protection rests on each action's own checks.
- **The key in force at run time is always the installation's own random key.** The package holds a mark in its place. The packer refuses a package in which the value
  derived from the commit still stands (`build_key_left`), and the installer checks it again before the upload.
- **A build runs in one fixed folder**, `/build/app` in every builder, because frameworks write their folder into the output (Next.js: `required-server-files.json`).
- **The framework's cache starts empty and is not packed** (Next.js: `.next/cache`, which keeps keys for 14 days). Neither are files of the build's timing (Next.js: `trace`,
  `trace-build`); their facts go to the provenance.

## 2. Nothing of a customer in a build

1. Values that differ per customer are given at run time, by binding or environment.
2. A page in the browser that needs public values reads `GET /.ever/app.json` from its own host: app id, name, gateway address,
   environment, public settings. No rebuild.
3. Where a value must be inside a file, the build writes `@@EVER:<NAME>@@`, declared in the configuration, one entry for each name and file with one context, the file
   written as `worker/…` or `assets/…`. The installer fills them in before upload, checks that no mark is left, and refuses the release otherwise (`mark_left`). A mark may not
   stand in a file whose name or integrity value contains its hash (`mark_in_hashed_file`). Each mark declares its context (JSON, script text, HTML, plain);
   the value is encoded for it, and values outside a safe alphabet are refused (`mark_value_unsafe`). The build checks the marks, and the installer checks them again
   before it fills them, since it trusts no package:
   - **Declared.** Every `@@EVER:` in a worker or static file is a mark declared for its name and that file. A migration holds none, since it is never filled
     (`mark_undeclared`, at its line).
   - **Hashed.** A file's name contains its hash when it holds the first 8 characters of the file's SHA-256 in hex, in either case, or in base64url. A file of the
     package contains its integrity value when it holds `sha256-`, `sha384-` or `sha512-` followed by that hash of the file in base64.
   - **Placed.** A mark stands where its context keeps the value in its place, or the build stops at the mark's line (`mark_unsafe_place`). Encoding alone cannot make
     a value safe in code.
     - A `json` or `script` mark stands inside the text of a string literal: `"…"`, `'…'`, or the text of a template literal, never in its `${…}`. It stands
       only in a script (`.js`, `.mjs`, `.cjs`), a JSON file (`.json`, `.webmanifest`), or an HTML file (`.html`, `.htm`, `.xhtml`, `.xht`, `.shtml`,
       `.svg`) inside a `<script>` element; elsewhere (CSS, XML, text) `\"` and `\uXXXX` are no escapes. A `<script>` counts only when its `type` is absent
       or empty, `module`, a JavaScript type (`text/javascript`, `application/javascript`, `text/ecmascript`, `application/ecmascript`) or a JSON type
       (`application/json`, `application/ld+json`, `importmap`, `speculationrules`), in any case: any other type holds HTML or another language, and a mark
       in it is refused.
     - It never stands in a tagged template, one with an identifier, a member such as `String.raw`, a `)` or a `]` right before its backtick (`` html`…` ``,
       `` sql`…` ``). A tag reads the cooked text, where `\u003C` is `<` again, and a tag may take its text as trusted markup.
     - An `html` mark stands only in an HTML file, in text between tags or in a quoted attribute value. It never stands in a tag, an attribute name, an unquoted
       value, a comment, or an element whose text is not HTML (`script`, `style`, `xmp`, `iframe`, `noembed`, `noframes`, `plaintext`). Nor does it stand in an
       attribute whose value HTML encoding cannot keep in place:
       - an event handler (any attribute whose name starts with `on`, in any case) or `style`, which hold script and CSS;
       - `srcdoc`, whose value is a whole HTML document, so its entities come back as tags;
       - a URL attribute (`href`, `src`, `action`, `formaction`, `xlink:href`, `poster`, `data`, `cite`, `background`, `ping`, `srcset`, `manifest`,
         `codebase`) before a `:`, `/`, `?` or `#` stands in the value, so the value would choose the scheme, and HTML encoding leaves `javascript:alert(1)`
         as it is. `https://@@EVER:HOST@@/`, `/@@EVER:PATH@@`, `#…` and `?q=…` are fine. A mark after a `javascript:`, `vbscript:` or `data:` scheme is
         refused too: there the value is the script or the document. In `srcset`, only the candidate after the last `,` counts.
     - A `plain` mark stands only in a text file: `.txt`, `.csv`, `.tsv`, or a name without an extension (`CNAME`). Its value is not encoded, so it never
       stands in HTML, script, JSON, CSS, XML, Markdown or a feed: printable ASCII still holds the `"`, `)` and `}` that leave a CSS string, and an XML or
       XHTML file may run script. A value inside CSS waits for a `css` context, which H68 does not have.

     A file's extension is matched in any case. The check guards against a mark placed by mistake. It reads a file the way a build writes one, not the way a
     parser built to catch every trick would. Its script reader takes a `/` as the start of a regular expression after an operator, a keyword such as `return`,
     a `}`, or the `)` that closes `if (…)`, `while (…)`, `for (…)` or `with (…)`, and as a division after any other value. Two limits are known and kept: a
     scheme spelled with entities (`java&#115;cript:`) is a trick, not a mistake, and is not caught; and `a++ / b` may be read as a regular expression.
   - **Encoded.** A value is at most 4 KiB. It never holds `@@EVER:`, nor any control character except a tab or a line feed, and a `plain` value is printable ASCII.
     - `html`: `&`, `<`, `>`, `"` and `'` become entities, and every character outside ASCII becomes `&#x…;`.
     - `json` and `script`: `\` and `"` are escaped with a backslash. These become `\uXXXX`: control characters, `'`, a backtick, `$`, `<`, `>`, `&`, `/`, U+2028,
       U+2029, and every character outside ASCII.

     A value written this way stays inside its string, its text or its attribute, and `</script>` in it stays text. A `script` or `json` value is string data
     when the code runs: what the code does with it (`innerHTML`, `eval`) is the app's to make safe, as with any data it reads.
   - **Never a secret.** A mark's value is never a secret: the static files are public, and the ledger's hash of a filled file would let a short value be
     guessed. The stage that maps the values to the marks refuses a secret setting or output as a value (`mark_value_unsafe`, T51).
   - **Ledger.** The hash of the filled bytes is `sha256:` over the lines `<part>/<path> sha256:<hex>`, one for every worker and static file after filling, sorted.
4. The build fails if it finds something that looks like a secret. A false alarm is cleared by a hash listed in the configuration and
   shown in the plan.

## 3. Life of a release

`built` → `checked` (document against the capability report: size of code, number and size of static files, needs; start time and memory as the builder measured them in its build sandbox, written in the provenance and never in the configuration, a finding and not a failure; licences, known faults) → `planned` (what will be created, what it may
cost, who can open it, what is public) → `approved` (a person, or a rule of the workspace) → `created` (needs, in the ledger) →
`migrated` → `uploaded` → `verified` (health, smoke tests through the gateway as a test person) → `live`.

- **Start time.** The cloud names the start time of a version it accepted. Above half of its limit the release goes on with the warning `start_near_limit`: the same code needed 506 to 897 ms of 1,000 in five uploads and was refused
  in a sixth. A refusal for start time is tried twice more before it counts, and then answers `limit_above_target` with the limit and the builder's own number, because the cloud names none.
- **Where customer code starts.** Never in the control plane and never on a machine of ours that is shared. Where the builder gave no numbers, the driver uploads the
  version without traffic and without needs after `approved` and before `migrated`, so that a start the cloud refuses is seen before a `contract` migration.
- A failure before `live` leaves the old release serving and says which step failed, what exists now and how to continue. Running
  it again continues.
- **Old code runs against the new schema** between `migrated` and `live`. So each migration is marked `expand` (the previous release
  keeps working; the default) or `contract` (it removes, renames or tightens). `contract` is allowed only when the release before
  already stopped using the thing, or when the release declares a pause; then the app answers `app_starting` until `live`. The check
  reads SQL for statements that remove or rewrite data and fails when the mark does not fit.
  The mark is the first line of the migration file, `-- ever: contract`; no mark means `expand`. A first line `-- ever:` with another word, in other letter case or with a blank before the colon, or such a line further down, is refused (`migration_mark`); if the document names the file as `contract`, that wins. Files made by a tool that cannot carry the
  line are named in the document under `needs[].migrations.contract`. A migration command (servers and clusters only) has the mark
  `needs[].migrations.commandPhase`; there it is the author's word, and the plan says so.
- Going back to an earlier release is offered only if its migrations are the beginning of the applied list and every later one is
  `expand`; otherwise the answer says why.
- One migrator: a lease per app and environment in the ledger. Applied migrations are recorded with their hash in the app's own
  database; a different hash for an applied one stops the release. Who runs them: the control plane through the provider's API on an
  edge cloud, a job on a cluster, the agent on a server, the shell on this computer. Always with the app's own database role, which owns only the app's
  database and is no administrator. A migration command runs in the app's own image with the app's rights and settings, never inside the process of the agent,
  the control plane or the shell. On an edge cloud the statements go to the app's own store only.
- Before a `contract` migration an export is made, restored into a scratch database and compared; where there is no room for that, the
  release stops and says so. The plan says when an export blocks the database.
- The test person of `verified` is a built-in principal of kind `service`; it is in no list of people.
- The switch to `live` is one step on every target. Each stage is safe to repeat for the same digest; another digest for the same app
  and environment is refused while one is in progress.
- The last 10 live releases are kept (changeable), as our packages by digest, not as the cloud's versions.
- Removing an app lists exactly what the ledger says it owns, offers an export, and works in two steps: "closed"
  at once, "deleted" after the wait of 14 days by default. The plan says what the kept data costs. The host stays free for 30 days. If
  the control plane is away when the wait ends, nothing is deleted.

## 4. The ledger

One record for each resource we created: `{ app, environment, target, kind, provider id, name, region, createdBy, release, hash of
settings }`, written **before** creation as `claimed`, then `owned`. Rules: only `owned` resources are changed or deleted; something
with our name but not in the ledger is reported and never touched; a difference made by hand is shown, and overwritten only after a
yes.

1. **Where it is.** In the customer's account or target, created first, under the name `ever-ledger-<installation id>`; a ledger of another installation in the same account is
   listed in the plan and never read or changed; the control plane keeps a copy and the one in
   the account wins. It names the one control plane that owns it. The deploy lock is a lease in it.
2. **Names** come from permanent ids: `<workspace id>-<app id>-<environment>-<need>-<six random characters>`, cut with a hash to the
   target's limit. Names that become public are chosen by the person and checked against reserved words.
3. **A claim that never became `owned`**: the resource is taken over only if exactly one resource has the claim's full name; otherwise
   the claim is dropped and the resource reported.
4. Every write is a compare-and-set on the ledger's version.
5. Before any delete the resource is read again; it is deleted only if provider id and name still equal the record. Nothing is ever
   deleted by name alone.
6. The gateway, its bindings, routes and DNS records are ledger records too.
7. The owning control plane changes only by one compare-and-set on the ledger, signed by the old and the new owner, and is refused while a lease
   is held. If the old owner is gone for good, the person who controls the cloud account writes a release record into the ledger with the cloud's own
   tools (one documented statement). A new owner takes the installation only with that record, a person's typed installation id and no lease held; the
   take-over stays in the ledger and is shown on every later plan. It is complete only when the gateway has accepted the new key (S2 §5 rule 1).

## 5. Catalogue entry

```yaml
schema: 1
id: notes                      # permanent
package: ghcr.io/…/notes@sha256:…
version: 1.4.0
source: { repo: https://github.com/…, commit: … , license: MIT, licenseClass: green }
builtBy: platform              # platform | author
reviewed: { date: …, by: …, level: listed }     # listed | verified
targets: { edge-cloud: tested, kubernetes: tested, node: untested, local: tested }
minimumPlatform: { ever-one: "…", ever-works: "…" }   # older installations do not offer the entry
price: { monthlyFloor: 0, note: "what the cloud charges at rest" }
```

- `verified` means: built by us from the public commit, signed by us, installed and opened by a test on each `tested` target in the
  last 30 days, its requested rights read by a person. It says nothing about the project's authors and never uses their marks as ours.
- An update arrives as an offer with the differences in rights, tools, needs and migrations. Automatic updates are a choice per app,
  only for releases that ask for nothing new.
- A withdrawn release stops new installs at once; running ones get a notice with a way out.
- Licences: green (permissive) installs; amber (copyleft) installs with the duties shown; red (no redistribution or no hosting)
  links only. The class is worked out by one shared table from the licence name. A product that shows fewer classes maps `green` and
  `amber` to its "may be installed" class and still shows the duties.

## 6. Proof

Fixtures in `fixtures/S6/`: two builds with one digest (a sample app and `build-twice.sh`); a server action with a bound value which, encrypted at run time,
decrypts with the installation's key and not with the one derived from the commit; forgotten mark, secret in a file, package changed after signing, wrong key,
broken step at each stage and continuing, foreign resource with our name, going back over a migration, licence classes, a package
built by one product and installed by the other.
- paths of 101, 255 and 256 bytes;
- one hostile package per case of "a reader trusts no archive"; one package from two builds of one commit of a framework with keys of its own.
