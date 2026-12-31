"""Exercise signed worker releases on Linux x86-64. Requires workerd and Bubblewrap."""
import argparse
import contextlib
import fcntl
import hashlib
import http.client
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time
from urllib.parse import urlsplit


def test_gateway(invoke, folder, *args, script):
    program = """
import http.client
import json
import os
from urllib.parse import urlsplit
url = urlsplit(os.environ["EVER_APP_URL"])
assert os.environ["EVER_ENVIRONMENT"] == "local"
assert url.hostname.endswith(".localhost")
assert "ONE_APP_WORKERD" not in os.environ and "ONE_API_KEY" not in os.environ
def read(path):
    conn = http.client.HTTPConnection("127.0.0.1",url.port,timeout=4)
    conn.request("GET",path,headers={"Host":url.netloc})
    res = conn.getresponse()
    assert res.status == 200
    return json.loads(res.read())
"""
    result = json.loads(invoke("dev", "test", "--json", "--dir", folder, *args, "--",
                               "python3", "-c", program + script))
    assert result == {"ephemeral":True, "status":"passed", "exitCode":0}


def exercise_sdk(home, sdk, invoke, serving, eventually):
    """Use a prebuilt, dependency-free ESM bundle supplied by the app SDK workspace."""
    repo = "https://github.com/acme/roles"
    invoke("app", "new", "roles", "--template", "worker", "--no-git")
    modules = home / "roles/dist"
    (modules / "app-sdk.mjs").write_bytes(sdk.read_bytes())
    (modules / "index.js").write_text("""
import { withApp } from "./app-sdk.mjs";
export default {
  fetch: withApp(async (request, {identity, app}) => {
    const path = new URL(request.url).pathname;
    if (path === "/admin") await app.requireRole(request, "admin");
    if (path === "/member") await app.requireRole(request, "user");
    return Response.json({kind: identity.kind, sub: identity.sub, roles: identity.roles,
                          environment: identity.env, local: app.config.local});
  })
};
""")
    with serving("dev", "--dir", "roles") as fetch:
        def who():
            status, body = fetch("/")
            assert status == 200, status
            return json.loads(body)
        visitor = who()
        assert visitor == {"kind":"nobody", "sub":"nobody", "roles":[], "environment":"local", "local":True}
        assert fetch("/admin")[0] == 403
        assert fetch("/member")[0] == 403
        assert fetch.people()["current"] == "Visitor"
        test_gateway(invoke, "roles", "--as", "ana", script='assert read("/admin")["sub"] == "per_ana"')
        assert json.loads(invoke("dev", "test", "--json", "--dir", "roles"))["status"] == "passed"
        assert who() == visitor
        invoke("dev", "test", "--dir", "roles", "--as", "unknown", expected=2)
        opened = json.loads(invoke("dev", "open", "--as", "ana", "--dir", "roles", "--json"))
        assert set(opened) == {"name", "url", "form", "person", "status"}
        assert opened["person"] == "Ana" and opened["form"] == "worker"
        assert opened["name"] == "roles" and who()["sub"] == "per_ana"
        assert fetch("/admin")[0] == 200 and fetch.people()["current"] == "Ana"
        test_gateway(invoke, "roles", script='assert read("/")["sub"] == "nobody"')
        assert fetch.people()["current"] == "Ana"
        invoke("dev", "open", "--as", "unknown", "--dir", "roles", "--json", expected=2)
        assert who()["sub"] == "per_ana"
        invoke("dev", "open", "--as", "Visitor", "--dir", "roles", "--json")
        assert who() == visitor
        assert fetch.people("Ana")["current"] == "Ana" and fetch("/admin")[0] == 200
        assert fetch.people("Visitor")["current"] == "Visitor" and fetch("/admin")[0] == 403
        invoke("dev", "as", "Ben", "--dir", "roles")
        assert who()["sub"] == "per_ben"
        assert fetch("/member")[0] == 200
        assert fetch("/admin")[0] == 403
        invoke("dev", "as", "Ana", "--dir", "roles")
        assert who()["sub"] == "per_ana"
        assert fetch("/admin")[0] == 200
        assert fetch("/admin", more={"Sec-Fetch-Site":"cross-site"})[0] == 403
    invoke("app", "keygen", "--out", "publisher.der")
    invoke("app", "pack", "--dir", "roles", "--repository", repo, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "e"*40)
    with serving("install", repo, "--publisher-key", "publisher.pem", "--remember-publisher",
                 "--release-file", "ever-app-release.json") as fetch:
        assert fetch("/admin")[0] == 403
        assert fetch("/member")[0] == 403
        person = json.loads(fetch("/")[1])
        assert person == {**visitor, "environment":"development", "local":False}
    with serving("app", "run", "roles") as fetch:
        assert fetch("/admin")[0] == 403
        assert json.loads(fetch("/")[1]) == person
    print("Bundled App SDK verified signed identities and role checks in dev, install and offline restart.")
    # Reuse the production SDK. New roles apply only to local development.
    app = home / "roles"
    document = app / ".works/works.yml"
    document.write_text(document.read_text() + """  access:
    roles:
      - name: editor
        description: Edit a document
""")
    settings = app / ".ever/dev.yml"
    settings.parent.mkdir(exist_ok=True)
    sheet = """groups:
  - name: writers
    roles: [editor]
people:
  - name: Jo
    groups: [writers]
  - name: Kim
    roles: [user]
"""
    settings.write_text(sheet)
    people = json.loads(invoke("dev", "people", "--dir", "roles", "--json"))
    assert set(people["people"]) == {"Ana", "Ben", "Visitor", "role-editor", "Jo", "Kim"}
    invoke("dev", "as", "unknown", "--dir", "roles", expected=2)
    with serving("dev", "--dir", "roles") as fetch:
        assert who() == visitor
        assert set(fetch.people()["people"]) == set(people["people"])
        assert fetch.people("Jo")["current"] == "Jo"
        assert who()["roles"] == ["user", "editor"]
        invoke("dev", "as", "jo", "--dir", "roles")
        eventually(lambda: who()["sub"] == "per_test_Jo")
        assert who()["roles"] == ["user", "editor"]
        assert fetch("/admin")[0] == 403
        assert fetch("/member")[0] == 200
        assert fetch("/member", more={"Sec-Fetch-Site":"cross-site"})[0] == 403
        invoke("dev", "as", "role-editor", "--dir", "roles")
        assert who()["sub"] == "per_test_role-editor"
        assert who()["roles"] == ["user", "editor"]
        invoke("dev", "as", "Kim", "--dir", "roles")
        assert who()["sub"] == "per_test_Kim"
        assert who()["roles"] == ["user"]
        settings.write_text(sheet.replace("roles: [user]", "roles: [admin]"))
        fetch.people("Kim",want=409)
        invoke("dev", "as", "Kim", "--dir", "roles", expected=2)
        eventually(lambda: fetch("/")[0] != 200)
        invoke("dev", "--dir", "roles", "--json", expected=2)
    with serving("dev", "--dir", "roles") as fetch:
        assert who() == visitor
        invoke("dev", "as", "Kim", "--dir", "roles")
        eventually(lambda: fetch("/admin")[0] == 200)
    settings.write_text("people: [{name: Ana}]")
    invoke("dev", "people", "--dir", "roles", expected=2)
    with serving("app", "run", "roles") as fetch:
        assert fetch("/admin")[0] == 403
        assert json.loads(fetch("/")[1]) == person
    print("Local test people, declared roles, group grants and selection isolation passed.")



def exercise_models(home, sdk, invoke, serving, eventually):
    """Run the bundled model client entry points against local workerd."""
    invoke("app", "new", "chat", "--template", "worker", "--no-git")
    root = home / "chat"
    manifest = root / ".works/works.yml"
    original = manifest.read_text()
    manifest.write_text(original + """  ai:
    classes:
      - name: chat
        purpose: Offline testing
""")
    (root / "dist/app-sdk.mjs").write_bytes(sdk.read_bytes())
    (root / "dist/index.js").write_text("""
import { withApp } from "./app-sdk.mjs";
export default {
  fetch: withApp(async (request, {app}) => {
    const path = new URL(request.url).pathname;
    const ai = app.ai(request);
    if (path === "/models") return Response.json(await ai.models.list());
    const body = {model:path === "/denied" ? "reasoning" : "chat",
      messages:path === "/empty" ? [] : [{role:"user", content:path.includes("tool") ? "#tool" : "Hello 世界"}],
      tools:[{type:"function", function:{name:"lookup"}}]};
    if (path.includes("stream")) return ai.chat.completions.create({...body,stream:true});
    return Response.json(await ai.chat.completions.create(body));
  })
};
""")
    offline = json.loads(invoke("dev", "as", "Ben", "--dir", "chat", "--json"))
    assert offline["person"] == "Ben" and offline["live"] is False
    assert not (home / "chat/.ever/gateway.lock").exists()
    with serving("dev", "--dir", "chat") as fetch:
        def reply(path):
            status, body = fetch(path)
            assert status == 200, (path, status, body[:100])
            return json.loads(body)
        assert [m["id"] for m in reply("/models")["data"]] == ["chat"]
        assert reply("/")["choices"][0]["message"]["content"] == "Echo: Hello 世界"
        assert reply("/tool")["choices"][0]["message"]["tool_calls"][0]["function"]["name"] == "lookup"
        for path, part in [("/stream", "Echo: Hello 世界"), ("/tool-stream", "lookup")]:
            code, body = fetch(path)
            assert code == 200 and part in body.decode() and body.strip().endswith(b"data: [DONE]")
        assert fetch("/denied")[0] == 403
        assert fetch("/empty")[0] == 400
        manifest.write_text(original)
        eventually(lambda: fetch("/models")[0] == 503)
    print("Bundled model client, private workerd binding, streaming, tools and error handling passed.")


def exercise_stores(home, invoke, serving, eventually):
    """Use real wrapped bindings and the real data socket through the gateway."""
    invoke("app", "new", "notebook", "--template", "worker", "--no-git")
    root = home / "notebook"
    manifest = root / ".works/works.yml"
    doc = manifest.read_text() + """  needs:
    - name: private-notes
      type: keyValue
      consistency: strong
    - name: other
      type: keyValue
"""
    manifest.write_text(doc)
    entry = root / "dist/index.js"
    source = r"""
export default {
  async fetch(req, env) {
    const path = new URL(req.url).pathname;
    const db = env.PRIVATE_NOTES;
    const key = "\u00e9/%_a";
    try {
      if (env.GATE || env.NAME || env.KEY || db.GATE || req.headers.get("x-ever-binding"))
        return new Response("binding leak", {status:500});
      if (path === "/revision") return new Response("next");
      if (path === "/save") {
        const first = await db.put(key, "one", { ifVersion:0, metadata:{who:"Jo"} });
        await db.put("\u00e9/%_b", "two");
        await db.put("\u00e9/xxb", "three", {expirationTtl:120});
        await db.put("blob", new Uint8Array([0,255,1,128]));
        await db.put("doc", JSON.stringify({hello:true}));
        return Response.json(first);
      }
      if (path === "/read") {
        const page = await db.list({prefix:"\u00e9/%_", limit:1});
        const next = await db.list({prefix:"\u00e9/%_", cursor:page.cursor, limit:1});
        return Response.json({
          keys:[page.keys[0].name, next.keys[0].name],
          final:next.list_complete,
          batch:Object.fromEntries(await db.getMany([key, "\u00e9/%_b", "absent"])),
          data:[...new Uint8Array(await db.get("blob",{type:"arrayBuffer"}))],
          doc:await db.get("doc","json"), other:await env.OTHER.get(key),
          stream:await new Response(await db.get(key,"stream")).text()
        });
      }
      if (path === "/replace") return Response.json(await db.put(key,"next",{ifVersion:1}));
      if (path === "/limit") return Response.json(await db.put(key,"drop",{expirationTtl:5}));
      if (path === "/remove") await db.delete(key);
      return Response.json(await db.getWithMetadata(key, {cacheTtl:5}));
    } catch (e) {
      return Response.json({status:e.status, limit:e.limit, message:e.message});
    }
  }
};
"""
    entry.write_text(source)
    invoke("app", "check", str(manifest))
    with serving("dev", "--dir", "notebook") as fetch:
        assert json.loads(fetch("/")[1])["value"] is None
        assert json.loads(fetch("/save")[1]) == {"version":1}
        assert json.loads(fetch("/save")[1])["status"] == 409
        assert json.loads(fetch("/limit")[1])["limit"] == "kv.ttlSeconds"
        for _ in range(2):
            test_gateway(invoke, "notebook", script="""
assert read("/")["value"] is None
assert read("/save")["version"] == 1
assert read("/remove")["value"] is None
""")
        assert json.loads(fetch("/")[1])["value"] == "one"
        assert json.loads(fetch("/read")[1]) == {
            "keys":["é/%_a", "é/%_b"], "final":True, "data":[0,255,1,128],
            "batch":{"é/%_a":"one", "é/%_b":"two", "absent":None},
            "other":None, "doc":{"hello":True}, "stream":"one"}
        entry.write_text(source.replace('"next"', '"updated"'))
        eventually(lambda: fetch("/revision") == (200, b"updated"))
        manifest.write_text(doc.replace("strong", "eventual"))
        eventually(lambda: fetch("/")[0] == 502)
        manifest.write_text(doc)
        eventually(lambda: fetch("/")[0] == 200)
        assert json.loads(fetch("/")[1]) == {
            "value":"one", "version":1, "expiration":None, "metadata":{"who":"Jo"}}
        assert json.loads(fetch("/replace")[1])["version"] > 1
        assert json.loads(fetch("/")[1])["value"] == "updated"

    invoke("app", "new", "parallel", "--template", "worker", "--no-git")
    (home / "parallel/.works/works.yml").write_text(doc)
    (home / "parallel/dist/index.js").write_text(source)
    with serving("dev", "--dir", "parallel") as other:
        assert json.loads(other("/")[1])["value"] is None
    assert "name: 'notebook'" in doc
    manifest.write_text(doc.replace("name: 'notebook'", "name: 'separate'"))
    with serving("dev", "--dir", "notebook") as other:
        assert json.loads(other("/")[1])["value"] is None
    manifest.write_text(doc)
    with serving("dev", "--dir", "notebook") as reopened:
        assert json.loads(reopened("/")[1])["value"] == "updated"
        assert json.loads(reopened("/remove")[1])["value"] is None
    manifest.write_text(doc.replace("type: keyValue", "type: queue"))
    invoke("dev", "--dir", "notebook", "--json", expected=2)
    manifest.write_text(doc)
    invoke("app", "keygen", "--out", "publisher.der")
    repo = "https://github.com/acme/notebook"
    invoke("app", "pack", "--dir", "notebook", "--repository", repo, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "a"*40, "--out", "notebook.json")
    invoke("install", repo, "--publisher-key", "publisher.pem", "--release-file", "notebook.json",
           "--dry-run", "--json", expected=2)
    print("Private KV bindings, paging, bytes, reload, durable restart, App and folder boundaries passed.")


def exercise_sql(home, invoke, serving, eventually):
    """The real worker cannot acquire schema or file privileges through the local binding."""
    invoke("app", "new", "ledger", "--template", "worker", "--no-git")
    root = home / "ledger"
    manifest = root / ".works/works.yml"
    doc = manifest.read_text() + """  needs:
    - { name: db, type: sql, engines: [sqlite], migrations: { dir: migrations } }
    - { name: spare, type: sql, engines: [sqlite], migrations: { dir: migrations } }
    - { name: cache, type: keyValue }
"""
    manifest.write_text(doc)
    migrations = root / "migrations"
    migrations.mkdir()
    first = migrations / "0001_init.sql"
    initial = "-- ever: expand\nCREATE TABLE notes (id INTEGER PRIMARY KEY, label TEXT NOT NULL UNIQUE);\n"
    first.write_text(initial)
    second = migrations / "0002_index.sql"
    index = "CREATE INDEX labels ON notes(label);\n"
    (root / "dist/index.js").write_text(r"""
export default {
  async fetch(req, env) {
    const db = env.DB;
    const add = db.prepare("INSERT INTO notes(label) VALUES (?1)");
    const list = db.prepare("SELECT id, label FROM notes ORDER BY id");
    async function denied(fn) {
      try { await fn(); return false; } catch { return true; }
    }
    const path = new URL(req.url).pathname;
    if (path === "/save") {
      const result = await db.batch([add.bind("it's here"), add.bind("second"), list]);
      await env.CACHE.put("count", String(result[2].results.length));
      return Response.json({changed: result[0].meta.changes, count:await env.CACHE.get("count")});
    }
    if (path === "/denied") return Response.json([
      await denied(() => db.batch([add.bind("third"),add.bind("second")])),
      await denied(() => db.prepare("DROP TABLE notes").run()),
      await denied(() => db.prepare("DELETE FROM __ever_migrations").run()),
      await denied(() => db.prepare("ATTACH ':memory:' AS other").run()),
      await denied(() => db.batch([env.SPARE.prepare("SELECT 1")])),
      await denied(() => add.bind(9007199254740992).run()),
      await denied(() => db.prepare("SELECT 1; SELECT 2").all())
    ]);
    return Response.json({
      rows: (await list.all()).results,
      first: await list.first("label"),
      other: await env.SPARE.prepare("SELECT id FROM notes").first(),
      count: await env.CACHE.get("count")
    });
  }
};
""")
    check = json.loads(invoke("app", "check", "ledger/.works/works.yml", "--local", "--json"))
    assert check["localReport"]["needs"]["sql"]["engines"] == ["sqlite"]
    empty = {"rows":[], "first":None, "other":None, "count":None}
    expected = {"rows":[{"id":1,"label":"it's here"},{"id":2,"label":"second"}],
                "first":"it's here","other":None,"count":"2"}
    with serving("dev", "--dir", "ledger") as fetch:
        assert json.loads(fetch("/")[1]) == empty
        assert json.loads(fetch("/save")[1]) == {"changed":1, "count":"2"}
        assert json.loads(fetch("/denied")[1]) == [True] * 7
        assert json.loads(fetch("/")[1]) == expected
        for _ in range(2):
            test_gateway(invoke, "ledger", script="""
assert read("/")["rows"] == [] and read("/")["count"] is None
assert read("/save")["count"] == "2"
""")
        assert json.loads(fetch("/")[1]) == expected
        second.write_text(index)
        eventually(lambda: fetch("/")[0] == 502)
    with serving("dev", "--dir", "ledger") as restarted:
        assert json.loads(restarted("/")[1]) == expected
    for invalid in [initial + "-- changed\n", "-- ever: contract\nDROP TABLE notes;",
                    "-- Ever: expand\nCREATE TABLE other(x);"]:
        first.write_text(invalid)
        invoke("dev", "--dir", "ledger", "--json", expected=2)
    first.write_text(initial)
    second.rename(root / "held.sql")
    invoke("dev", "--dir", "ledger", "--json", expected=2)
    (root / "held.sql").rename(second)
    third = migrations / "0003_extra.sql"
    fourth = migrations / "0004_extra.sql"
    third.write_text("CREATE TABLE extra(id INTEGER PRIMARY KEY);")
    fourth.write_text("DROP TABLE notes;")
    invoke("dev", "--dir", "ledger", "--json", expected=2)
    # A partial application of the preceding batch would make this retry fail.
    third.write_text("CREATE TABLE extra(id INTEGER PRIMARY KEY, label TEXT);")
    fourth.write_text("CREATE INDEX extra_labels ON extra(label);")
    with serving("dev", "--dir", "ledger") as restarted:
        assert json.loads(restarted("/")[1]) == expected
    invoke("app", "keygen", "--out", "publisher.der")
    repo = "https://github.com/acme/ledger"
    args = ("app", "pack", "--dir", "ledger", "--repository", repo, "--tag", "v1.0.0",
            "--key", "publisher.der", "--commit", "a" * 40, "--json")
    a = json.loads(invoke(*args, "--out", "ledger.json"))
    b = json.loads(invoke(*args, "--out", "ledger-again.json"))
    assert a["package"] == b["package"]
    signed = (repo, "--publisher-key", "publisher.pem", "--release-file", "ledger.json", "--json")
    verified = json.loads(invoke("app", "verify", *signed))
    assert verified["package"] == a["package"] and len(verified["migrations"]) == 8
    for migration in verified["migrations"]:
        name, file = migration["path"].split("/")
        assert name in ["db", "spare"] and migration["phase"] == "expand"
        assert migration["digest"] == "sha256:" + hashlib.sha256((migrations / file).read_bytes()).hexdigest()
    refused = json.loads(invoke("install", *signed, "--dry-run", expected=2))
    assert "migration" in refused["reason"]
    previous = ("--previous", "ledger.json", "--previous-digest", a["package"])
    upgrade = ("app", "pack", "--dir", "ledger", "--repository", repo, "--tag", "v1.1.0",
               "--key", "publisher.der", "--commit", "b"*40, "--json")
    # Adding to db shifts every file of spare in the archive. Prefixes are per database.
    fifth = migrations / "0005_tags.sql"
    fifth.write_text("CREATE TABLE tags(id INTEGER PRIMARY KEY);")
    manifest.write_text(doc.replace("type: keyValue", "type: keyValue, consistency: strong"))
    newer = json.loads(invoke(*upgrade, "--out", "ledger-next.json"))
    check = (repo + "/releases/tag/v1.1.0", "--publisher-key", "publisher.pem",
             "--release-file", "ledger-next.json")
    report = json.loads(invoke("app", "verify", *check, *previous, "--digest", newer["package"], "--json"))
    review = report["review"]
    assert review["previous"]["package"] == a["package"] and review["package"] == newer["package"]
    assert review["schemaChanges"] == [{"store": name, "retained": 4, "added": 1}
                                       for name in ["db", "spare"]]
    assert review["serviceChanges"] == [{"name": "cache", "change": "changed",
                                         "before": "keyValue", "after": "keyValue"}]
    assert not review["toolChanges"] and "CREATE TABLE" not in str(review)
    assert "4 retained  1 added" in invoke("app", "verify", *check, *previous)
    invoke("app", "verify", *check, "--previous", "ledger.json", expected=2)
    invoke("app", "verify", *check, "--previous-digest", a["package"], expected=2)
    wrong = json.loads(invoke("app", "verify", *check, *previous[:-1], newer["package"], "--json", expected=2))
    assert "previous release" in wrong["reason"] and "review" not in wrong
    shortened = json.loads(invoke("app", "verify", *signed, "--previous", "ledger-next.json",
                                  "--previous-digest", newer["package"], expected=2))
    assert "migrations_ahead" in shortened["reason"]
    # New SQL is valid alone. Changing even one previously applied file stops publication.
    fourth.write_text("CREATE INDEX extra_labels_v2 ON extra(label);")
    invoke(*upgrade, "--out", "ledger-changed.json")
    for verb in ["verify", "publish"]:
        drift = json.loads(invoke("app", verb, *check[:-1], "ledger-changed.json",
                                  *previous, "--json", expected=2))
        assert "migrations_ahead" in drift["reason"] and "review" not in drift
    fourth.write_text("DROP TABLE notes;")
    invoke(*args, "--out", "destructive.json", expected=2)
    assert not (home / "destructive.json").exists()
    print("SQLite and KV, isolated tests, restrictions, rollback, migration drift, restart and signed inspection passed.")


def exercise_tools(home, invoke, serving):
    invoke("app", "new", "paper", "--template", "worker", "--no-git")
    root = home / "paper"
    manifest = root / ".works/works.yml"
    doc = manifest.read_text() + "  tools: { openapi: ./openapi.yml, include: [listNotes] }\n"
    manifest.write_text(doc)
    api = root / "openapi.yml"
    definition = """openapi: 3.1.0
info: { title: Paper, version: 1.0.0 }
paths:
  /api/notes:
    get:
      operationId: listNotes
      description: List notes
      responses:
        '200':
          description: Notes
          content:
            application/json:
              schema:
                type: array
                items: { $ref: '#/components/schemas/Note' }
components:
  schemas:
    Note: { type: string }
"""
    api.write_text(definition)
    invoke("app", "check", "--local", "paper/.works/works.yml")
    (root / "dist/index.js").write_text("""
export default { fetch(request) {
  if (new URL(request.url).pathname === '/api/notes') return Response.json(['one']);
  return new Response('missing', {status:404});
} };
""")
    with serving("dev", "--dir", "paper") as fetch:
        assert json.loads(fetch("/api/notes")[1]) == ["one"]
        assert fetch("/mcp")[0] == 404
    invoke("app", "keygen", "--out", "publisher.der")
    repo = "https://github.com/acme/paper"
    invoke("app", "pack", "--dir", "paper", "--repository", repo, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "a" * 40, "--out", "tools.json")
    signed = (repo, "--publisher-key", "publisher.pem", "--release-file", "tools.json", "--json")
    verified = json.loads(invoke("app", "verify", *signed))
    expected = {"name":"paper__listNotes", "description":"List notes", "method":"GET", "path":"/api/notes",
                "effect":"read", "input":{"type":"object","properties":{},"required":[],"additionalProperties":False},
                "output":{"type":"array","items":{"type":"string"}}}
    wire = json.dumps(expected, sort_keys=True, separators=(",",":")).encode()
    assert verified["tools"] == [{"name":"paper__listNotes", "effect":"read",
                                  "hash":"sha256:" + hashlib.sha256(wire).hexdigest()}]
    assert "tools" in json.loads(invoke("install", *signed, "--dry-run", expected=2))["reason"]
    api.write_text(definition.replace("description: List notes","description: List recent notes"))
    pack = ("app", "pack", "--dir", "paper", "--repository", repo,
            "--key", "publisher.der", "--commit", "b" * 40)
    invoke(*pack, "--tag", "v1.1.0", "--out", "new-tools.json")
    before = ("--previous", "tools.json", "--previous-digest", verified["package"])
    compare = ("app", "verify", repo, "--publisher-key", "publisher.pem", "--json", *before, "--release-file")
    revised = json.loads(invoke(*compare, "new-tools.json"))
    delta = revised["review"]["toolChanges"]
    assert delta == [{"name":"paper__listNotes","change":"changed",
                      "before":verified["tools"][0],"after":revised["tools"][0]}]
    assert delta[0]["before"]["hash"] != delta[0]["after"]["hash"]
    assert "List recent notes" not in str(revised)
    invoke(*pack, "--tag", "v1.0.0", "--out", "replaced-tools.json")
    assert "tag changed" in json.loads(invoke(*compare, "replaced-tools.json", expected=2))["reason"]
    first = json.loads(invoke(*compare, "tools.json"))
    assert not first["review"]["toolChanges"]
    for bad in [definition.replace("#/components/schemas/Note","https://example.invalid/"),
                definition.replace("operationId: listNotes","operationId: unlisted"),
                definition + "paths: {}\n"]:
        api.write_text(bad)
        invoke("dev", "--dir", "paper", "--json", expected=2)
    api.write_text(definition)
    manifest.write_text(doc.replace("./openapi.yml", "../openapi.yml"))
    invoke("dev", "--dir", "paper", "--json", expected=2)
    print("Signed OpenAPI description, canonical hash, read route and refusal of unsupported tool access passed.")


MAIL_WORKER = """
export default { async fetch(request, env) {
  const part = new URL(request.url).pathname;
  if (part === '/') return Response.json({ready: true});
  const letter = {
    to: ['ana@example.invalid'],
    subject: 'Notebook shared <img src=x>',
    text: 'Open your test notebook.\\n<script>throw 1</script>'
  };
  if (part === '/foreign') letter.to.push('person@example.com');
  if (part === '/empty') letter.to = [];
  if (part === '/limit') letter.to = Array(21).fill('user@example.invalid');
  if (part === '/large') letter.text = 'a'.repeat(17500);
  if (part === '/html') letter.html = '<b>test</b>';
  if (part === '/spoof') letter.from = 'me@example.invalid';
  if (part === '/bad') letter.subject = 'line\\nnext';
  const headers = {'content-type': part === '/plain' ? 'text/plain' : 'application/json'};
  if (part === '/identity') headers['x-ever-identity'] = 'test';
  if (part === '/auth') headers.authorization = 'test';
  const route = part === '/read' ? '/preview/mail' : '/v1/mail';
  const res = await env.EVER.fetch(env.EVER_GATEWAY_URL + route, {
    method: 'POST', headers, body: JSON.stringify(letter)
  });
  return Response.json({status: res.status, data: res.ok ? await res.json() : null});
} };
"""


EVENT_WORKER = """
export default { async fetch(r, env) {
  const part = new URL(r.url).pathname;
  if (part === '/') return Response.json({ready:true});
  const data = {title: 'New note <img src=x>', revision: 1};
  const event = {name: 'note.created', id: 'evt-first', time:'2026-12-29T08:30:01Z', data};
  if (part === '/foreign') event.name = 'note.updated';
  if (part === '/id') delete event.id;
  if (part === '/time') event.time = 'yesterday';
  if (part === '/missing') delete data.title;
  if (part === '/none') delete event.data;
  if (part === '/type') data.title = 5;
  if (part === '/minimum') data.revision = 0;
  if (part === '/field') data.author = 'Ana';
  if (part === '/extra') event.target = 'someone';
  if (part === '/large') data.title = 'a'.repeat(65536);
  if (part === '/second') event.id = 'evt-second';
  const headers = {'content-type': part === '/plain' ? 'text/plain' : 'application/json'};
  if (part === '/identity') headers['x-ever-identity'] = 'test';
  if (part === '/auth') headers.authorization = 'test';
  const route = part === '/read' ? '/preview/events' : part === '/mail' ? '/v1/mail' : '/v1/events';
  const payload = JSON.stringify(event);
  const res = await env.EVER.fetch(env.EVER_GATEWAY_URL + route, {
    method: 'POST', headers, body: part === '/duplicate' ?
      payload.replace('"revision":1', '"revision":0,"revision":1') : payload
  });
  return Response.json({status: res.status, data: res.ok ? await res.json() : null});
} };
"""

EVENT_SCHEMA = """{
  "type":"object", "required":["title","revision"], "additionalProperties":false,
  "properties":{"title":{"type":"string","minLength":1},"revision":{"type":"integer","minimum":1}}
}"""

EVENT_DOC = """  events:
    emits:
      - name: note.created
        schema: ./events/note.created.json
"""


def exercise_events(home, invoke, serving, eventually):
    invoke("app", "new", "notebook", "--template", "worker", "--no-git")
    root = home / "notebook"
    (root / "dist/index.js").write_text(EVENT_WORKER)
    file = root / ".works/works.yml"
    original = file.read_text()
    schema = root / "events/note.created.json"
    schema.parent.mkdir()
    headers = {"X-Ever-Outbox":"events"}
    with serving("dev", "--dir", "notebook") as fetch:
        assert json.loads(fetch("/send")[1])["status"] == 404
        assert fetch.people(extra=headers) is None
    doc = original + EVENT_DOC
    file.write_text(doc)
    check = ("app", "check", "--local", "--json", "notebook/.works/works.yml")
    assert not json.loads(invoke(*check, expected=1))["valid"]
    for bad in ['{"type":"object","$ref":"https://other.invalid"}', '{"type":"object","type":"integer"}',
                '{"type":"number","minimum":"one"}', '{"type":"bad"}', 'x' * 17000]:
        schema.write_text(bad)
        assert not json.loads(invoke(*check, expected=1))["valid"]
    schema.write_text(EVENT_SCHEMA)
    (root / "alias").symlink_to(schema.parent, target_is_directory=True)
    for wrong in ("./alias/note.created.json", "../events/note.created.json", "/events/note.created.json"):
        file.write_text(doc.replace("./events/note.created.json", wrong))
        assert not json.loads(invoke(*check, expected=1))["valid"]
    file.write_text(doc)
    info = json.loads(invoke(*check))
    assert info["valid"] and not info["localReport"]["services"]["eventRetries"]
    test_gateway(invoke, "notebook", script='assert read("/send")["status"] == 202')
    with serving("dev", "--dir", "notebook") as fetch:
        assert fetch.people(extra=headers) == []
        assert fetch.people(extra={"X-Ever-Outbox":"list"}) is None
        assert fetch("/.ever/local", more=headers)[0] != 200
        assert json.loads(fetch("/send")[1]) == {"status":202, "data":{"status":"captured","delivered":False}}
        for path in ("id","time","missing","none","type","minimum","field","extra","duplicate","foreign"):
            assert json.loads(fetch("/" + path)[1]) == {"status":400,"data":None}, path
        for path, want in (("plain",415),("large",413),("identity",403),("auth",403),("read",404),("mail",404)):
            assert json.loads(fetch("/" + path)[1]) == {"status":want,"data":None}, path
        entries = fetch.people(extra=headers)
        assert len(entries) == 1 and entries[0]["data"]["title"] == "New note <img src=x>"
        fetch.people(extra={**headers, "X-Ever-Preview":"untrusted"}, want=403)
        fetch.people(extra={**headers, "Origin":"https://other.invalid"}, want=403)
        fetch.people("Ana", extra=headers, want=403)
        assert "events" not in fetch.people("Ana")
        assert json.loads(fetch("/second")[1])["status"] == 202
        assert [x["id"] for x in fetch.people(extra=headers)] == ["evt-second","evt-first"]
        schema.write_text(EVENT_SCHEMA.replace('"minimum":1','"minimum":2'))
        eventually(lambda: fetch("/")[0] == 502)
        fetch.people(extra=headers, want=409)
        schema.write_text(EVENT_SCHEMA)
        eventually(lambda: fetch("/")[0] == 200)
        assert len(fetch.people(extra=headers)) == 2
        for _ in range(98):
            assert json.loads(fetch("/send")[1])["status"] == 202
        assert json.loads(fetch("/send")[1])["status"] == 429
    file.write_text(doc + "  mail: {sends: true}\n")
    with serving("dev", "--dir", "notebook") as fetch:
        assert fetch.people(extra=headers) == [] and fetch.people(extra={"X-Ever-Outbox":"list"}) == []
        assert json.loads(fetch("/send")[1])["status"] == 202
        assert fetch.people(extra={"X-Ever-Outbox":"list"}) == []
    invoke("app", "keygen", "--out", "publisher.der")
    invoke("app", "pack", "--dir", "notebook", "--repository", "https://github.com/acme/notebook",
           "--tag", "v1.0.0", "--key", "publisher.der", "--commit", "a" * 40, "--out", "events.json", expected=2)
    assert not (home / "events.json").exists()
    file.write_text(doc + "    listens: [{name: note.updated, path: /incoming}]\n")
    invoke("dev", "--dir", "notebook", expected=2)
    print("Local events passed. Schema, bounds, private operator display, pause, restart and delivery refusal.")


def adopt_prebuilt(home, invoke, serving):
    """Start from an existing provider project and reopen the same signed worker offline."""
    root = home / "adopted"
    (root / "dist").mkdir(parents=True)
    (root / "wrangler.jsonc").write_text("""{
      // main, account_id, deployment secrets and commands stay in this project.
      "account_id": "PRIVATE_VALUE",
      "build": {"command":"touch unexpected"},
      "main": "./dist/index.js",
      "compatibility_date": "2026-01-01",
      "vars": {"ENDPOINT":"https://example.invalid/PRIVATE_VALUE"},
    }""")
    entry = root / "dist/index.js"
    entry.write_text("export default {fetch(r, env){return Response.json({from:'worker', private:!!env.ENDPOINT})}};")
    plan = json.loads(invoke("app", "draft", "--dir", "adopted", "--name", "adopted", "--json"))
    assert plan["providerNeeds"] == ["settings"] and "PRIVATE_VALUE" not in str(plan)
    invoke("app", "init", "--dir", "adopted", "--name", "adopted", "--from-draft", plan["digest"])
    assert "PRIVATE_VALUE" not in (root / ".works/works.yml").read_text()
    test_gateway(invoke, "adopted", script='assert read("/") == {"from":"worker","private":False}')
    url = "https://github.com/acme/adopted"
    invoke("app", "pack", "--dir", "adopted", "--repository", url, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "7" * 40, "--out", "adopted.json")
    entry.write_text("throw new Error('later edit');")
    invoke("install", url, "--publisher-key", "publisher.pem", "--release-file", "adopted.json",
           "--remember-publisher", "--no-run")
    with serving("app", "run", url) as fetch:
        assert json.loads(fetch("/")[1]) == {"from":"worker","private":False}
    assert not (root / "unexpected").exists() and not (home / "unexpected").exists()
    print("Prebuilt worker adoption, isolated test, signed installation and offline launch passed.")


def exercise_mail(home, invoke, serving, eventually):
    invoke("app", "new", "letters", "--template", "worker", "--no-git")
    root = home / "letters"
    file = root / ".works/works.yml"
    original = file.read_text()
    (root / "dist/index.js").write_text(MAIL_WORKER)
    headers = {"X-Ever-Outbox":"list"}
    with serving("dev", "--dir", "letters") as fetch:
        assert json.loads(fetch("/send")[1])["status"] == 404
        assert fetch.people(extra=headers) is None
    doc = original + "  mail: {sends: true}\n"
    file.write_text(doc)
    check = json.loads(invoke("app", "check", "--local", "--json", "letters/.works/works.yml"))
    assert check["valid"] and not check["localReport"]["services"]["mail"]
    assert any(issue["code"] == "service_unavailable" for issue in check["issues"])
    test_gateway(invoke, "letters", script='assert read("/send")["status"] == 202')
    with serving("dev", "--dir", "letters") as fetch:
        assert fetch.people(extra=headers) == []
        assert fetch("/.ever/local", more=headers)[0] != 200
        assert json.loads(fetch("/send")[1])["status"] == 202
        for path, want in (("bad",400), ("empty",400), ("limit",400), ("foreign",400),
                           ("large",413), ("html",400), ("spoof",400), ("plain",415),
                           ("identity",403), ("auth",403), ("read",404)):
            assert json.loads(fetch("/" + path)[1]) == {"status":want, "data":None}, path
        messages = fetch.people(extra=headers)
        assert len(messages) == 1 and messages[0]["to"] == ["ana@example.invalid"]
        assert "<script>" in messages[0]["text"]
        fetch.people(extra={**headers, "X-Ever-Preview":"untrusted"}, want=403)
        fetch.people(extra={**headers, "Origin":"https://other.invalid"}, want=403)
        fetch.people("Ana", extra=headers, want=403)
        assert "messages" not in fetch.people("Ana")
        assert json.loads(fetch("/send")[1]) == {"status":202, "data":{"status":"captured","delivered":False}}
        assert len(fetch.people(extra=headers)) == 2
        file.write_text(original)
        eventually(lambda: fetch("/")[0] == 502)
        fetch.people(extra=headers, want=409)
        file.write_text(doc)
        eventually(lambda: fetch("/")[0] == 200)
        assert len(fetch.people(extra=headers)) == 2
    with serving("dev", "--dir", "letters") as fetch:
        assert fetch.people(extra=headers) == []
        for _ in range(100):
            assert json.loads(fetch("/send")[1])["status"] == 202
        assert json.loads(fetch("/send")[1])["status"] == 429
        assert len(fetch.people(extra=headers)) == 100
    invoke("app", "keygen", "--out", "publisher.der")
    repo = "https://github.com/acme/letters"
    invoke("app", "pack", "--dir", "letters", "--repository", repo, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "a" * 40, "--out", "letters.json")
    plan = json.loads(invoke("install", repo, "--publisher-key", "publisher.pem", "--release-file",
                             "letters.json", "--dry-run", "--json", expected=2))
    assert plan["status"] == "refused" and plan["review"]["expandedRights"]
    assert any(line["right"]["kind"] == "sends_mail" and line["change"] == "added"
               for line in plan["review"]["rights"])
    assert "Notebook shared" not in str(plan)
    file.write_text(doc.replace("{sends: true}", "{receives: {path: /inbox}}"))
    invoke("dev", "--dir", "letters", expected=2)
    print("Private test mail passed. Separate operator channel, address restrictions, pause, restart and delivery refusal.")


def exercise_settings(home, invoke, serving, eventually, command, env):
    invoke("app", "new", "gauge", "--template", "worker", "--no-git")
    root = home / "gauge"
    manifest = root / ".works/works.yml"
    doc = manifest.read_text() + """  env:
    - {name: GREETING, value: 'sample greeting'}
    - {name: SAMPLE_TOKEN, secret: true, prompt: {description: 'Local test value', required: true}}
    - {name: EXTRA, secret: true, prompt: {description: 'Extra', required: false}}
"""
    manifest.write_text(doc)
    private = root / ".ever"
    private.mkdir(mode=0o700, exist_ok=True)
    file = private / "secrets.env"
    value = 'fake-été "\\$HOME" # data=1'
    def git(*args):
        subprocess.run(["git", *args], cwd=root, env=env, check=True, capture_output=True)
    git("init", "--quiet")
    env["SAMPLE_TOKEN"] = "unused-parent-fixture"
    env["EXTRA"] = "unused-parent-fixture"
    (root / ".env").write_text("EXTRA=unused-from-dotenv\n")
    def local(*args, expected=0, data=None):
        proc = subprocess.run(command + list(args), env=env, cwd=root, capture_output=True,
                              input=data, stdin=subprocess.DEVNULL if data is None else None,
                              text=True, timeout=30)
        assert not any(w in proc.stdout + proc.stderr for w in ("fake-", "unused-", "sample greeting"))
        assert proc.returncode == expected, (args[0], proc.returncode, expected)
        return proc.stdout + proc.stderr
    def status(code=0):
        return json.loads(local("status", "--local", "--json", expected=code))
    manifest.write_text(doc.replace("required: true", "required: true, group: sample"))
    assert "grouped features" in local("status", "--local", expected=2)
    manifest.write_text(doc)
    assert status(1)["settings"] == {"SAMPLE_TOKEN":"missing", "EXTRA":"missing", "GREETING":"set"}
    assert status(1)["next"] == "ever one dev settings set SAMPLE_TOKEN --stdin"
    assert "status --local" in local("dev", expected=2)
    def set_input(name, text, expected=0):
        return local("dev", "settings", "set", name, "--stdin", "--json", data=text, expected=expected)
    def clear(name):
        return json.loads(local("dev", "settings", "clear", name, "--json"))
    def settings():
        return json.loads(local("dev", "settings", "list", "--json"))
    listed = settings()
    assert listed["settings"] == [
        {"name": "EXTRA", "required": False, "input": True, "set": False},
        {"name": "GREETING", "required": True, "input": False, "set": True},
        {"name": "SAMPLE_TOKEN", "required": True, "input": True, "set": False}]
    assert listed["next"] == status(1)["next"]
    for bad in ["", "fake-one\nfake-two", "fake-bad\x00", "x"*8193]:
        set_input("SAMPLE_TOKEN", bad, 2)
    set_input("GREETING", "fake-constant", 2)
    set_input("UNKNOWN", "fake-unknown", 2)
    ignored = root / ".gitignore"
    original_ignore = ignored.read_bytes()
    ignored.write_text("public/\n")
    set_input("SAMPLE_TOKEN", "fake-unignored", 2)
    ignored.write_text(".ever/secrets.env\n")
    set_input("SAMPLE_TOKEN", "fake-unsafe-temp", 2)
    ignored.write_bytes(original_ignore)
    assert not file.exists() and not list(private.glob(".inputs-*"))
    assert json.loads(set_input("SAMPLE_TOKEN", value+"\n"))["changed"]
    assert file.stat().st_mode & 0o777 == 0o600
    assert file.read_text() == "SAMPLE_TOKEN=" + value + "\n"
    assert not json.loads(set_input("SAMPLE_TOKEN", value))["changed"]
    lock = os.open(private, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        assert "busy" in set_input("SAMPLE_TOKEN", "fake-locked", 2)
    finally:
        os.close(lock)
    assert file.read_text() == "SAMPLE_TOKEN=" + value + "\n"
    assert json.loads(set_input("EXTRA", "fake-extra"))["set"]
    assert clear("EXTRA") == {"name": "EXTRA", "changed": True, "set": False}
    assert not clear("EXTRA")["changed"]
    assert file.read_text() == "SAMPLE_TOKEN=" + value + "\n"
    file.chmod(0o400)
    set_input("SAMPLE_TOKEN", "fake-other", 2)
    file.chmod(0o600)
    assert file.read_text() == "SAMPLE_TOKEN=" + value + "\n"
    local("app", "check", "--local", "--json")
    assert clear("SAMPLE_TOKEN")["changed"]
    assert status(1)["next"] == listed["next"]
    assert "local_preview_unavailable" in local("app", "check", "--local", "--json", expected=1)
    def write(text):
        file.write_text("# dev only\r\nSAMPLE_TOKEN=" + text + "\r\n", encoding="utf-8")
    write(value)
    file.chmod(0o644)
    assert "chmod 600" in local("status", "--local", expected=2)
    file.chmod(0o600)
    assert status()["settings"] == {"SAMPLE_TOKEN":"set", "EXTRA":"missing", "GREETING":"set"}
    assert "SAMPLE_TOKEN  set" in local("status", "--local")
    local("app", "check", "--local")
    invoke("app", "keygen", "--out", "publisher.der")
    repo = "https://github.com/acme/gauge"
    def sign(name):
        invoke("app", "pack", "--dir", "gauge", "--repository", repo, "--tag", "v1.0.0",
               "--key", "publisher.der", "--commit", "a" * 40, "--out", name)
        signed = json.loads((home / name).read_bytes())
        check = json.loads(invoke("app", "verify", repo, "--publisher-key", "publisher.pem",
                                  "--release-file", name, "--json"))
        assert check["package"] == signed["digest"]
        assert signed.pop("signature")
        return signed

    release = sign("one.json")
    write("fake-different")
    assert release == sign("two.json")
    signed = (repo, "--publisher-key", "publisher.pem", "--release-file", "one.json", "--json")
    assert "settings" in json.loads(invoke("install", *signed, "--dry-run", expected=2))["reason"]
    write(value)
    code = """
export default { async fetch(request, env) {
  console.log(env.SAMPLE_TOKEN);
  if (env.EXTRA !== undefined || env.GREETING !== 'sample greeting') return new Response('bad', {status:500});
  const data = new TextEncoder().encode(env.SAMPLE_TOKEN);
  const bytes = new Uint8Array(await crypto.subtle.digest('SHA-256', data));
  const result = Array.from(bytes, b => b.toString(16).padStart(2, '0')).join('');
  return Response.json(result === ORIGINAL ? 1 : result === ROTATED ? 2 : 0);
} };
"""
    def marker(test_value):
        return json.dumps(hashlib.sha256(test_value.encode()).hexdigest())
    (root / "dist/index.js").write_text(code.replace("ORIGINAL", marker(value)).replace("ROTATED", marker("fake-rotated")))
    test_gateway(invoke, "gauge", script='assert "SAMPLE_TOKEN" not in os.environ and read("/") == 1')
    with serving("dev", "--dir", "gauge") as fetch:
        assert fetch("/") == (200, b"1")
        set_input("SAMPLE_TOKEN", "fake-rotated")
        assert file.read_bytes() == b"# dev only\r\nSAMPLE_TOKEN=fake-rotated\r\n"
        eventually(lambda: fetch("/") == (200, b"2"))
        assert clear("SAMPLE_TOKEN")["changed"]
        eventually(lambda: fetch("/")[0] == 502)
        set_input("SAMPLE_TOKEN", value)
        eventually(lambda: fetch("/") == (200, b"1"))
        write(value + "\nEXTRA_2=fake-unknown")
        eventually(lambda: fetch("/")[0] == 502)
        write(value)
        eventually(lambda: fetch("/") == (200, b"1"))
        manifest.write_text(doc.replace("name: EXTRA,", "name: EXTRA_ALT,"))
        eventually(lambda: fetch("/")[0] == 502)
        manifest.write_text(doc)
        eventually(lambda: fetch("/") == (200, b"1"))
        file.chmod(0o644)
        eventually(lambda: fetch("/")[0] == 502)
        file.chmod(0o600)
        eventually(lambda: fetch("/") == (200, b"1"))
    for bad in ["", "fake-test\nSAMPLE_TOKEN=fake-repeat", "fake-test\nGREETING=bad",
                "fake-test\nfake-unknown=bad", "fake-test\nbad line", "fake-test\x00", "x"*65537]:
        write(bad)
        status(2)
    write(value)
    file.rename(private / "original")
    file.symlink_to("original")
    status(2)
    set_input("SAMPLE_TOKEN", "fake-symlink", 2)
    file.rename(private / "reference")
    file.hardlink_to(private / "original")
    status(2)
    set_input("SAMPLE_TOKEN", "fake-hardlink", 2)
    asset = root / "dist/alias.txt"
    asset.hardlink_to(file)
    invoke("app", "pack", "--dir", "gauge", "--repository", repo, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "a" * 40, "--out", "rejected.json", expected=2)
    assert not (home / "rejected.json").exists()
    asset.rename(private / "extra")
    file.rename(private / "alias")
    write(value)
    file.chmod(0o600)
    status()
    git("add", "--force", ".ever/secrets.env")
    assert "git rm --cached" in local("dev", expected=2)
    assert "git rm --cached" in local("deploy", "--plan", expected=2)
    assert "git rm --cached" in local("status", "--local", expected=2)
    assert "git rm --cached" in set_input("SAMPLE_TOKEN", "fake-tracked", 2)
    print("Local settings OK. Explicit bindings, no host fallback, rotation, paused preview, redaction, signed isolation and Git guard.")


def exercise(home, binary, runtime, router, sdk=None, models=False, stores=False, sql=False, tools=False, settings_test=False, mail=False, events=False):
    repo = "https://github.com/acme/clock"
    env = dict(PATH=str(binary.parent) + os.pathsep + os.environ["PATH"], HOME=str(home))
    if runtime:
        env["ONE_APP_WORKERD"] = str(runtime)
    command = [str(router), "one"] if router else [str(binary)]

    def invoke(*args, expected=0, settings=None):
        proc = subprocess.run(command + list(args), env=settings or env, cwd=home, capture_output=True,
                              stdin=subprocess.DEVNULL, text=True, timeout=30)
        assert proc.returncode == expected, (args[0], proc.returncode, proc.stderr, proc.stdout[:250])
        if args[:2] == ("app", "pack") and expected == 2 and "--dir" in args and args[args.index("--dir") + 1] == "clock":
            assert "ASCII" in proc.stderr and "bundler" in proc.stderr
        return proc.stdout

    @contextlib.contextmanager
    def serving(*args):
        process = subprocess.Popen(command + [*args, "--json"], cwd=home, env=env, text=True,
                                   stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, start_new_session=True)
        try:
            line = process.stdout.readline()
            if not line:
                raise RuntimeError(process.stderr.read()[:300])
            ready = json.loads(line)
            assert ready["status"] == "serving" and ready["outbound"] == "disabled", ready.get("reason")
            assert ready["form"] == "worker" and ready["gateway"] == "local"
            addr = urlsplit(ready["url"])
            assert addr.hostname.endswith(".localhost")

            def fetch(path, host=addr.netloc, more=None):
                if path == "keys":
                    home = f"apps.localhost:{addr.port}"
                    con = http.client.HTTPConnection("127.0.0.1", addr.port, timeout=4)
                    try:
                        con.request("GET", "/.well-known/ever-apps/jwks.json", headers={"Host": home})
                        res = con.getresponse()
                        assert res.status == 200
                        return f"http://{home}", json.loads(res.read())["keys"]
                    finally:
                        con.close()
                connection = http.client.HTTPConnection("127.0.0.1", addr.port, timeout=4)
                try:
                    connection.request("GET", path, headers={"Host": host, **(more or {})})
                    response = connection.getresponse()
                    if response.status == 200:
                        assert "default-src 'self'" in response.getheader("content-security-policy", "")
                        assert not response.getheader("set-cookie")
                    return response.status, response.read()
                finally:
                    connection.close()

            assert fetch("/", "foreign.invalid")[0] == 404
            host = f"apps.localhost:{addr.port}"
            origin = f"http://{host}"
            def panel(name=None, method="POST", extra=None, path="/.ever/local", want=200):
                conn = http.client.HTTPConnection("127.0.0.1", addr.port, timeout=5)
                try:
                    headers = {"Host":host}
                    if method == "POST":
                        headers.update({"Origin":origin,"Sec-Fetch-Site":"same-origin",
                                        "X-Ever-Preview":urlsplit(ready.get("peopleUrl","")).fragment})
                    if name:
                        headers["X-Ever-Person"] = name
                    conn.request(method, path, headers={**headers, **(extra or {})})
                    res = conn.getresponse()
                    body = res.read()
                    assert res.status == want, (res.status, want)
                    if want != 200:
                        return None
                    assert res.getheader("cache-control") == "no-store"
                    assert not res.getheader("set-cookie")
                    assert not res.getheader("access-control-allow-origin")
                    assert "frame-ancestors 'none'" in res.getheader("content-security-policy", "")
                    return body if method == "GET" else json.loads(body)
                finally:
                    conn.close()
            if args[0] == "dev":
                duplicate = json.loads(invoke(*args, "--json"))
                assert duplicate == {**ready, "reused": True}
                parsed = urlsplit(ready["peopleUrl"])
                assert parsed.netloc == host and parsed.path == "/.ever/local" and len(parsed.fragment) == 43
                html = panel(method="GET")
                assert parsed.fragment.encode() not in html and addr.hostname.encode() not in html
                assert b"Test people" in html and b"script" in html
                panel("Ana",extra={"X-Ever-Preview":""},want=403)
                panel("Ana",extra={"Origin":f"http://{addr.netloc}"},want=403)
                panel("Ana",extra={"Sec-Fetch-Site":"cross-site"},want=403)
                panel("Ana",path="/.ever/local?user=Ana",want=403)
                panel("unknown",want=409)
                fetch.people = panel
            else:
                assert "peopleUrl" not in ready
                assert fetch("/.ever/local",host)[0] != 200
            yield fetch
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGINT)
            output, errors = process.communicate(timeout=15)
            if settings_test:
                assert "fake-" not in line + output + errors

    def eventually(check):
        deadline = time.monotonic() + 14
        while not check():
            if time.monotonic() > deadline:
                raise RuntimeError("local worker did not reach expected state")
            time.sleep(.2)

    if events:
        return exercise_events(home, invoke, serving, eventually)
    if mail:
        return exercise_mail(home, invoke, serving, eventually)
    if settings_test:
        return exercise_settings(home, invoke, serving, eventually, command, env)
    if tools:
        return exercise_tools(home, invoke, serving)
    if sql:
        return exercise_sql(home, invoke, serving, eventually)
    if stores:
        return exercise_stores(home, invoke, serving, eventually)
    if models:
        return exercise_models(home, sdk, invoke, serving, eventually)
    if sdk:
        return exercise_sdk(home, sdk, invoke, serving, eventually)

    invoke("app", "new", "clock", "--template", "worker", "--no-git")
    invoke("app", "check", "clock/.works/works.yml")
    entry = home / "clock/dist/index.js"
    modules = entry.parent
    with serving("dev", "--dir", "clock") as fetch:
        assert json.loads(fetch("/")[1])["message"] == "Hello from your App"
        assert json.loads(fetch("/health.json")[1])["status"] == "ok"
        assert fetch("/unknown")[0] == 404
        (modules / "text.js").write_text('export const message = "café";\n', encoding="utf-8")
        updated = """import { message } from "./text.js";
export default {
  async fetch(req) {
    if (new URL(req.url).pathname === "/network") {
      try { await fetch("http://127.0.0.1:8123/"); return new Response("unexpected"); }
      catch { return new Response("offline"); }
    }
    return new Response(message, { headers: { "Set-Cookie": "ignored=1" } });
  }
};
"""
        entry.write_text(updated)
        eventually(lambda: fetch("/") == (200, "café".encode()))
        assert fetch("/network") == (200, b"offline")
        entry.write_text("export default {")
        eventually(lambda: fetch("/")[0] >= 500)
        entry.write_text(updated)
        eventually(lambda: fetch("/") == (200, "café".encode()))
        # The worker must be able to verify the gateway signature with a trusted key.
        # Only pass the public key set, never a deployment credential or the raw identity.
        origin, keys = fetch("keys")
        probe = """
export default {
  async fetch(req, env) {
    const decode = value => Uint8Array.from(atob(value.replace(/-/g,"+").replace(/_/g,"/")), c=>c.charCodeAt(0));
    const read = value => JSON.parse(new TextDecoder().decode(decode(value)));
    const [header, payload, signature] = req.headers.get("X-Ever-Identity").split(".");
    const h = read(header);
    const path = "/.well-known/ever-apps/jwks.json";
    const home = env.EVER_GATEWAY_URL;
    const keys = (await (await env.EVER.fetch(home + path)).json()).keys;
    if (env.KEY || env.FIELD || env.NEXT || req.headers.has("x-ever-local-worker"))
      return new Response("unexpected internal binding");
    for (const field of req.headers.keys()) {
      if (field === "forwarded" || field.startsWith("x-forwarded-")) return new Response("unexpected forwarding data");
    }
    if (home !== TRUSTED_ORIGIN || env.EVER_APP_ID !== "app_local" || env.EVER_ENVIRONMENT !== "local" ||
        env.EVER_APP_TOKEN || !keys.every(key => TRUSTED_KEYS.some(k => k.kid === key.kid && k.x === key.x && k.y === key.y)) ||
        (await env.EVER.fetch("https://example.invalid" + path)).status !== 403 ||
        (await env.EVER.fetch(home + "/.ever/admin/v1/access")).status !== 404)
      return new Response("wrong binding");
    const jwk = keys.find(key => key.kid === h.kid);
    const alg = {name:"ECDSA", namedCurve:"P-256", hash:"SHA-256"};
    if (!jwk || h.typ !== "ever-identity+jwt" || h.alg !== "ES256") return new Response("wrong key");
    const key = await crypto.subtle.importKey("jwk", jwk, alg, false, ["verify"]);
    if (!await crypto.subtle.verify(alg, key, decode(signature), new TextEncoder().encode(header+"."+payload)))
      return new Response("bad signature");
    const claims = read(payload);
    const now = Math.floor(Date.now()/1000);
    if (claims.iss !== TRUSTED_ORIGIN || claims.aud !== "app:app_local:local" || claims.wks !== "wks_local" ||
        claims.env !== "local" || claims.nbf > now || claims.exp <= now || "sid" in claims)
      return new Response("wrong scope");
    return Response.json({name:claims.name, kind:claims.kind, sub:claims.sub, roles:claims.roles});
  }
};
"""
        entry.write_text(probe.replace("TRUSTED_KEYS", json.dumps(keys)).replace("TRUSTED_ORIGIN", json.dumps(origin)))
        visitor = {"kind": "nobody", "sub": "nobody", "roles": []}

        def identity(headers=None):
            code, body = fetch("/", more=headers)
            if code == 200 and body.startswith(b"{"):
                return json.loads(body)
            return None

        eventually(lambda: identity() == visitor)
        select = ["dev", "as", "Ana", "--dir", "clock", "--json"]
        for key, value in [("EVER_APP_TOKEN", "test-only"), ("EVER_ENVIRONMENT", "production"),
                           ("EVER_SERVICES_URL", "https://service.invalid")]:
            invoke(*select, expected=2, settings={**env, key: value})
        choice = json.loads(invoke(*select))
        assert choice["person"] == "Ana" and choice["live"] is True
        assert "url" not in choice and "peopleUrl" not in choice
        ana = identity()
        assert ana["sub"] == "per_ana" and "admin" in ana["roles"] and ana["kind"] == "person"
        assert identity({"Forwarded": "for=untrusted", "X-Forwarded-Host": "untrusted",
                         "X-Forwarded-For": "untrusted", "X-Forwarded-Proto": "untrusted",
                         "X-Forwarded-Extra": "untrusted", "X-Ever-Local-Worker": "untrusted"}) == ana
        assert identity({"Origin": "https://example.invalid"}) == visitor
        assert identity({"Sec-Fetch-Site": "cross-site"}) == visitor
        assert identity() == ana
        invoke("dev", "--dir", "clock", "as", "ben")
        assert identity()["name"] == "Ben" and identity()["roles"] == ["user"]
        for _ in range(4):
            invoke("dev", "as", "visitor", "--dir", "clock")
            assert identity() == visitor
            invoke(*select)
            assert identity() == ana
        updated = updated.replace("async fetch(req) {", """async fetch(req, env) {
    if (new URL(req.url).pathname === "/profile") {
      const pub = await env.EVER.fetch(env.EVER_GATEWAY_URL + "/.well-known/ever-apps/jwks.json");
      return Response.json({ environment:env.EVER_ENVIRONMENT, keys:(await pub.json()).keys.map(k=>k.kid) });
    }""")
        entry.write_text(updated)
        eventually(lambda: fetch("/") == (200, "café".encode()))

    # Issuer keys are per folder. Process and browser credentials are per run.
    with serving("dev", "--dir", "clock") as restarted_dev:
        _, same_keys = restarted_dev("keys")
        assert same_keys == keys
        profile = json.loads(restarted_dev("/profile")[1])
        assert profile["keys"] == [k["kid"] for k in keys]
        assert profile["environment"] == "local"
        assert restarted_dev.people()["current"] == "Ana"
    # A second folder with the same App name cannot share an issuer or selection.
    import hashlib
    import shutil
    clone = home / "copy"
    shutil.copytree(home / "clock", clone, ignore=shutil.ignore_patterns(".ever"))
    with serving("dev", "--dir", "copy") as another:
        assert another("keys")[1] != keys
        assert another.people()["current"] == "Visitor"
    identity = hashlib.sha256(os.fsencode(clone.resolve())).hexdigest()
    issuer = home / ".ever/dev/gateways" / (identity + ".issuer")
    assert issuer.stat().st_mode & 0o777 == 0o700
    for private in ("seal", "signing.db"):
        assert (issuer / private).stat().st_mode & 0o777 == 0o600
    # Corrupted private material must stop the preview before it advertises a URL.
    (issuer / "seal").write_text("no key")
    invoke("dev", "--dir", "copy", "--json", expected=2)
    print("Folder key continuity, isolated issuers and refusal of a damaged local vault passed.")

    invoke("app", "keygen", "--out", "publisher.der")
    # The shared package accepts ASCII JS. Exercise a literal in dev, then
    # retain the same response using the escape a bundler would produce.
    invoke("app", "pack", "--dir", "clock", "--repository", repo, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "a"*40, expected=2)
    (modules / "text.js").write_text('export const message = "caf\\u00e9";\n')
    packed = json.loads(invoke("app", "pack", "--dir", "clock", "--repository", repo, "--tag", "v1.0.0",
                              "--key", "publisher.der", "--commit", "a"*40, "--json"))
    options = ["install", repo, "--publisher-key", "publisher.pem", "--release-file", "ever-app-release.json"]
    assert json.loads(invoke(*options, "--json", "--dry-run"))["package"] == packed["package"]
    invalid = {**env, "ONE_APP_WORKERD": "untrusted-relative-path"}
    invoke(*options, "--remember-publisher", "--json", settings=invalid, expected=2)
    if runtime and not (binary.parent.parent / "libexec/ever-one/workerd").is_file():
        unset = {k: v for k, v in env.items() if k != "ONE_APP_WORKERD"}
        invoke(*options, "--remember-publisher", "--json", settings=unset, expected=2)
    assert not (home / ".ever/apps").exists()
    invoke(*options, "--resource", "res_test", "--dry-run", "--json", expected=2)
    with serving(*options, "--remember-publisher") as fetch:
        assert fetch("/") == (200, "café".encode())
        installed = json.loads(fetch("/profile")[1])
        assert installed["environment"] == "development" and installed["keys"]
        assert not {k["kid"] for k in keys}.intersection(installed["keys"])
    entry.write_text("export default {}")
    with serving("app", "run", "clock") as fetch:
        assert fetch("/") == (200, "café".encode())
        restarted = json.loads(fetch("/profile")[1])
        assert restarted["environment"] == "development" and restarted["keys"] != installed["keys"]
    assert json.loads(invoke("app", "versions", "clock", "--json"))["versions"][0]["current"]
    # The worker may also serve an independent, prebuilt browser bundle.
    mixed = "https://github.com/acme/hybrid"
    invoke("app", "new", "hybrid", "--template", "worker", "--no-git")
    manifest = home / "hybrid/.works/works.yml"
    doc = manifest.read_text() + """      assets:
        dir: public
        notFound: none
        runWorkerFirst:
          - /api/*
"""
    manifest.write_text(doc)
    site = home / "hybrid/public"
    (site / "api").mkdir(parents=True)
    (site / "api/item").write_bytes(b"must go to worker")
    (site / "index.html").write_bytes(b"<h1>hybrid</h1>")
    (site / "404.html").write_bytes(b"custom missing")
    (site / "file.bin").write_bytes(bytes(range(256)))
    (home / "hybrid/dist/index.js").write_text("""
export default {
  async fetch(req, env) {
    if (new URL(req.url).pathname === "/api/file")
      return env.ASSETS.fetch(new URL("/file.bin", req.url));
    return new Response("worker");
  }
};
""")
    invoke("app", "check", str(manifest))
    with serving("dev", "--dir", "hybrid") as fetch:
        assert fetch("/") == (200, b"<h1>hybrid</h1>")
        assert fetch("/file.bin?x=1") == (200, bytes(range(256)))
        assert fetch("/api/item") == (200, b"worker")
        assert fetch("/api/file") == (200, bytes(range(256)))
        assert fetch("/missing") == (200, b"worker")
        (site / "index.html").write_bytes(b"new")
        eventually(lambda: fetch("/") == (200, b"new"))
        manifest.write_text(doc.replace("notFound: none", "notFound: 404"))
        eventually(lambda: fetch("/missing") == (404, b"custom missing"))
        manifest.write_text(doc.replace("notFound: none", "notFound: index"))
        eventually(lambda: fetch("/missing") == (200, b"new"))
        manifest.write_text(doc.replace("dir: public", "dir: dist"))
        eventually(lambda: fetch("/")[0] >= 500)
        manifest.write_text(doc)
        eventually(lambda: fetch("/missing") == (200, b"worker"))
    invoke("app", "pack", "--dir", "hybrid", "--repository", mixed, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "b"*40, "--out", "mixed.json")
    (site / "index.html").write_bytes(b"later edit")
    install = ["install", mixed, "--publisher-key", "publisher.pem", "--release-file", "mixed.json"]
    with serving(*install, "--remember-publisher") as fetch:
        assert fetch("/") == (200, b"new")
        assert fetch("/api/item") == (200, b"worker")
        assert fetch("/api/file") == (200, bytes(range(256)))
    with serving("app", "run", "hybrid") as fetch:
        assert fetch("/") == (200, b"new")
        assert fetch("/api/item") == (200, b"worker")
    adopt_prebuilt(home, invoke, serving)
    # Only the development binding may answer declared chat classes, without a provider.
    invoke("app", "new", "assistant", "--template", "worker", "--no-git")
    ai = home / "assistant/.works/works.yml"
    original = ai.read_text()
    ai.write_text(original + """  ai:
    classes:
      - name: chat
        purpose: Test the local conversation
""")
    (home / "assistant/dist/index.js").write_text("""
export default {
  async fetch(req, env) {
    const test = new URL(req.url).pathname;
    const home = env.EVER_GATEWAY_URL;
    if (test === "/models") return env.EVER.fetch(home + "/v1/ai/models");
    const body = { model: test === "/refuse" ? "reasoning" : "chat",
      stream: test.includes("stream"),
      tools: [{type:"function",function:{name:"test_action"}}],
      messages: [{role:"user",content:test.includes("tool") ? "#tool" : "Hello"}] };
    const response = await env.EVER.fetch(home + "/v1/ai/chat/completions",
      { method:"POST",body: test === "/invalid" ? "{" : JSON.stringify(body) });
    if (!response.headers.get("X-Ever-Request-Id")) return new Response("no request id", {status:500});
    return response;
  }
};
""")
    invoke("app", "check", str(ai))
    with serving("dev", "--dir", "assistant") as fetch:
        assert [m["id"] for m in json.loads(fetch("/models")[1])["data"]] == ["chat"]
        assert json.loads(fetch("/answer")[1])["choices"][0]["message"]["content"] == "Echo: Hello"
        tool = json.loads(fetch("/tool")[1])["choices"][0]
        assert tool["finish_reason"] == "tool_calls" and tool["message"]["tool_calls"][0]["function"]["name"] == "test_action"
        for path in ["/stream", "/tool-stream"]:
            chunks = fetch(path)[1].decode().strip().split("\n\n")
            assert chunks[-1] == "data: [DONE]"
            parts = [json.loads(chunk.removeprefix("data: "))["choices"][0] for chunk in chunks[:-1]]
            assert parts[0]["delta"]["role"] == "assistant"
            assert parts[-1]["finish_reason"] == ("stop" if path == "/stream" else "tool_calls")
        assert fetch("/invalid")[0] == 400
        refused = fetch("/refuse")
        assert refused[0] == 403 and json.loads(refused[1])["error"]["code"] == "not_granted"
        ai.write_text(original)
        eventually(lambda: fetch("/models")[0] == 404)
    ai.write_text(original + """  ai:
    classes:
      - name: chat
        purpose: Test the local conversation
""")
    ai_repo = "https://github.com/acme/assistant"
    invoke("app", "pack", "--dir", "assistant", "--repository", ai_repo, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "d"*40, "--out", "assistant.json")
    invoke("install", ai_repo, "--publisher-key", "publisher.pem", "--release-file", "assistant.json",
           "--dry-run", "--json", expected=2)
    print("Worker starter, reload, signed people, isolation, asset routing, local model, signature and offline run passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("workerd", type=Path, nargs="?", help="Omit to exercise the packaged runtime")
    parser.add_argument("--router", type=Path)
    parser.add_argument("--sdk", type=Path, help="Run the separate bundled App SDK integration test")
    parser.add_argument("--models", action="store_true", help="Exercise the SDK model client")
    parser.add_argument("--events", action="store_true", help="Exercise validated local events with no delivery")
    parser.add_argument("--mail", action="store_true", help="Exercise local test mail with no delivery")
    parser.add_argument("--settings", action="store_true", help="Exercise explicit local runtime settings")
    parser.add_argument("--tools", action="store_true", help="Exercise signed OpenAPI metadata")
    parser.add_argument("--sql", action="store_true", help="Exercise SQLite migrations and the private data service")
    parser.add_argument("--stores", action="store_true", help="Exercise the private local KV service")
    args = parser.parse_args()
    if args.models and not args.sdk:
        parser.error("--models requires --sdk")
    with tempfile.TemporaryDirectory(prefix="one-worker-test-") as directory:
        exercise(Path(directory), args.binary.resolve(), args.workerd and args.workerd.resolve(),
                 args.router and args.router.resolve(), args.sdk and args.sdk.resolve(), args.models, args.stores, args.sql, args.tools, args.settings, args.mail, args.events)
