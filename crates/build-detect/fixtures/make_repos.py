"""Writes H11's detector fixture corpus (spec 032 / H11, A-H11-7): small repositories, one
directory each, under `fixtures/repos/`. Run it from anywhere, then
`UPDATE_GOLDEN=1 cargo test -p ever-one-build-detect --test dockerfiles` and review the diff."""
import io
import json
import os
import shutil

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "repos")
fixtures = {}


def fx(name, files):
    assert name not in fixtures, name
    fixtures[name] = files


def pkg(name, scripts, deps=None, engines=None, dev=None, pm=None):
    d = {"name": name, "version": "1.0.0", "scripts": scripts, "dependencies": deps or {}}
    if dev:
        d["devDependencies"] = dev
    if engines:
        d["engines"] = engines
    if pm:
        d["packageManager"] = pm
    return json.dumps(d, indent=2) + "\n"


LOCKS = {
    "npm": ("package-lock.json", '{"lockfileVersion":3}\n'),
    "pnpm": ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
    "yarn": ("yarn.lock", "# yarn lockfile v1\n"),
    "bun": ("bun.lock", "{}\n"),
}

# ── Node.js ────────────────────────────────────────────────────────────────────────────────
servers = {
    "express": ({"express": "^4.19.2"}, "const app = require('express')();\napp.get('/', (_q, r) => r.send('ok'));\napp.listen(process.env.PORT || 3000);\n"),
    "fastify": ({"fastify": "^4.28.0"}, "const f = require('fastify')();\nf.get('/', async () => 'ok');\nf.listen({ port: process.env.PORT || 3000, host: '0.0.0.0' });\n"),
    "koa": ({"koa": "^2.15.0"}, "const Koa = require('koa');\nnew Koa().use(c => { c.body = 'ok'; }).listen(process.env.PORT || 3000);\n"),
    "hono": ({"hono": "^4.5.0", "@hono/node-server": "^1.12.0"}, "const { serve } = require('@hono/node-server');\nconst { Hono } = require('hono');\nserve({ fetch: new Hono().get('/', c => c.text('ok')).fetch, port: Number(process.env.PORT || 3000) });\n"),
}
for server, (deps, code) in servers.items():
    for pm in ["npm", "pnpm", "yarn", "bun"]:
        lock, lock_text = LOCKS[pm]
        fx(f"node-{server}-{pm}", {
            "package.json": pkg(f"{server}-{pm}", {"start": "node server.js"}, deps),
            lock: lock_text,
            "server.js": code,
        })
for v, how in [("18", ".nvmrc"), ("20", ".node-version"), ("22", "engines"), ("21", ".tool-versions")]:
    files = {
        "package.json": pkg(f"versioned-{v}", {"start": "node index.js"}, {"express": "^4.19.2"},
                            engines={"node": f">={v}"} if how == "engines" else None),
        "package-lock.json": LOCKS["npm"][1],
        "index.js": servers["express"][1],
    }
    if how == ".nvmrc":
        files[".nvmrc"] = f"v{v}\n"
    elif how == ".node-version":
        files[".node-version"] = f"{v}.11.1\n"
    elif how == ".tool-versions":
        files[".tool-versions"] = f"nodejs {v}.7.0\n"
    fx(f"node-version-{how.strip('.').replace('-', '')}-{v}", files)
fx("node-typescript-build", {
    "package.json": pkg("ts-api", {"build": "tsc -p .", "start": "node dist/index.js"}, {"express": "^4.19.2"}, dev={"typescript": "^5.5.0"}),
    "package-lock.json": LOCKS["npm"][1],
    "tsconfig.json": '{"compilerOptions":{"outDir":"dist","module":"commonjs"}}\n',
    "src/index.ts": "import express from 'express';\nexpress().listen(Number(process.env.PORT || 3000));\n",
})
fx("node-nest", {
    "package.json": pkg("nest-api", {"build": "nest build", "start": "nest start", "start:prod": "node dist/main"},
                        {"@nestjs/core": "^10.3.0", "@nestjs/common": "^10.3.0", "@nestjs/platform-express": "^10.3.0"},
                        dev={"@nestjs/cli": "^10.4.0"}),
    "package-lock.json": LOCKS["npm"][1],
    "nest-cli.json": '{"sourceRoot":"src"}\n',
    "src/main.ts": "import { NestFactory } from '@nestjs/core';\n",
})
for pm in ["npm", "pnpm", "yarn"]:
    lock, lock_text = LOCKS[pm]
    fx(f"node-next-{pm}", {
        "package.json": pkg(f"next-{pm}", {"dev": "next dev", "build": "next build", "start": "next start"},
                            {"next": "14.2.5", "react": "18.3.1", "react-dom": "18.3.1"}),
        lock: lock_text,
        "next.config.js": "module.exports = {};\n",
        "app/page.js": "export default function Page() { return 'ok'; }\n",
    })
fx("node-remix", {
    "package.json": pkg("remix-app", {"build": "remix vite:build", "start": "remix-serve ./build/server/index.js"},
                        {"@remix-run/node": "^2.10.0", "@remix-run/react": "^2.10.0", "@remix-run/serve": "^2.10.0"}),
    "package-lock.json": LOCKS["npm"][1],
    "vite.config.ts": "export default {};\n",
    "app/root.tsx": "export default function App() { return null; }\n",
})
fx("node-procfile", {
    "package.json": pkg("proc-node", {}, {"express": "^4.19.2"}),
    "package-lock.json": LOCKS["npm"][1],
    "Procfile": "web: node web.js --port $PORT\n",
    "web.js": servers["express"][1],
})

# ── Python ─────────────────────────────────────────────────────────────────────────────────
flask_app = "from flask import Flask\napp = Flask(__name__)\n\n@app.get('/')\ndef index():\n    return 'ok'\n"
fastapi_app = "from fastapi import FastAPI\napp = FastAPI()\n\n@app.get('/')\ndef index():\n    return 'ok'\n"
fx("py-flask-pip", {"requirements.txt": "flask==3.0.3\ngunicorn==22.0.0\n", "app.py": flask_app})
fx("py-flask-pip-311", {"requirements.txt": "flask==3.0.3\ngunicorn==22.0.0\n", "app.py": flask_app, ".python-version": "3.11.9\n"})
fx("py-fastapi-pip", {"requirements.txt": "fastapi==0.111.0\nuvicorn==0.30.1\n", "main.py": fastapi_app})
fx("py-fastapi-pip-310", {"requirements.txt": "fastapi==0.111.0\nuvicorn==0.30.1\n", "main.py": fastapi_app, ".python-version": "3.10\n"})
fx("py-fastapi-poetry", {
    "pyproject.toml": '[tool.poetry]\nname = "api"\nversion = "0.1.0"\ndescription = ""\nauthors = []\n\n[tool.poetry.dependencies]\npython = "^3.12"\nfastapi = "^0.111"\nuvicorn = "^0.30"\n\n[build-system]\nrequires = ["poetry-core"]\nbuild-backend = "poetry.core.masonry.api"\n',
    "poetry.lock": "# poetry lock\n",
    "main.py": fastapi_app,
})
fx("py-fastapi-uv", {
    "pyproject.toml": '[project]\nname = "api"\nversion = "0.1.0"\nrequires-python = ">=3.12"\ndependencies = ["fastapi>=0.111", "uvicorn>=0.30"]\n',
    "uv.lock": "version = 1\n",
    "main.py": fastapi_app,
})
fx("py-flask-pipenv", {
    "Pipfile": '[packages]\nflask = "*"\ngunicorn = "*"\n\n[requires]\npython_version = "3.12"\n',
    "Pipfile.lock": "{}\n",
    "app.py": flask_app,
})
django_files = lambda name: {
    "manage.py": "#!/usr/bin/env python\nimport os, sys\nos.environ.setdefault('DJANGO_SETTINGS_MODULE', '%s.settings')\n" % name,
    f"{name}/__init__.py": "",
    f"{name}/settings.py": "SECRET_KEY = 'x'\nALLOWED_HOSTS = ['*']\n",
    f"{name}/wsgi.py": "from django.core.wsgi import get_wsgi_application\napplication = get_wsgi_application()\n",
}
fx("py-django-pip", {"requirements.txt": "django==5.0.7\ngunicorn==22.0.0\n", **django_files("shop")})
fx("py-django-poetry", {
    "pyproject.toml": '[tool.poetry]\nname = "blog"\nversion = "0.1.0"\ndescription = ""\nauthors = []\n\n[tool.poetry.dependencies]\npython = "^3.12"\ndjango = "^5.0"\ngunicorn = "^22.0"\n',
    "poetry.lock": "# poetry lock\n",
    **django_files("blog"),
})
fx("py-procfile", {"requirements.txt": "flask==3.0.3\ngunicorn==22.0.0\n", "web.py": flask_app, "Procfile": "web: gunicorn web:app --bind 0.0.0.0:$PORT\n"})
fx("py-fastapi-tool-versions", {"requirements.txt": "fastapi==0.111.0\nuvicorn==0.30.1\n", "main.py": fastapi_app, ".tool-versions": "python 3.11.4\n"})

# ── Go ─────────────────────────────────────────────────────────────────────────────────────
main_go = 'package main\n\nimport (\n\t"net/http"\n\t"os"\n)\n\nfunc main() {\n\thttp.ListenAndServe(":"+os.Getenv("PORT"), nil)\n}\n'
for v in ["1.21", "1.22", "1.23"]:
    fx(f"go-root-main-{v.replace('.', '')}", {"go.mod": f"module example.com/svc\n\ngo {v}\n", "main.go": main_go})
fx("go-cmd-api", {"go.mod": "module example.com/api\n\ngo 1.22\n", "cmd/api/main.go": main_go, "internal/x/x.go": "package x\n"})
fx("go-cmd-server", {"go.mod": "module example.com/server\n\ngo 1.22.5\n", "cmd/server/main.go": main_go})
fx("go-toolchain", {"go.mod": "module example.com/t\n\ngo 1.22\n\ntoolchain go1.23.1\n", "main.go": main_go})
fx("go-gin", {"go.mod": "module example.com/gin\n\ngo 1.22\n\nrequire github.com/gin-gonic/gin v1.10.0\n", "main.go": main_go})
fx("go-procfile", {"go.mod": "module example.com/p\n\ngo 1.22\n", "main.go": main_go, "Procfile": "web: ./bin/app --addr :$PORT\n"})

# ── Rust ───────────────────────────────────────────────────────────────────────────────────
main_rs = "fn main() {\n    println!(\"ok\");\n}\n"
fx("rust-bin", {"Cargo.toml": '[package]\nname = "svc"\nversion = "0.1.0"\nedition = "2021"\n', "src/main.rs": main_rs})
fx("rust-bin-locked", {"Cargo.toml": '[package]\nname = "api-server"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\naxum = "0.7"\n', "Cargo.lock": "version = 3\n", "src/main.rs": main_rs})
fx("rust-named-bin", {"Cargo.toml": '[package]\nname = "tools"\nversion = "0.1.0"\nedition = "2021"\n\n[[bin]]\nname = "web"\npath = "src/main.rs"\n', "src/main.rs": main_rs})
fx("rust-toolchain-file", {"Cargo.toml": '[package]\nname = "pinned"\nversion = "0.1.0"\nedition = "2021"\n', "rust-toolchain.toml": '[toolchain]\nchannel = "1.79.0"\n', "src/main.rs": main_rs})
fx("rust-tool-versions", {"Cargo.toml": '[package]\nname = "asdf"\nversion = "0.1.0"\nedition = "2021"\n', ".tool-versions": "rust 1.80.1\n", "src/main.rs": main_rs})
fx("rust-procfile", {"Cargo.toml": '[package]\nname = "worker"\nversion = "0.1.0"\nedition = "2021"\n', "src/main.rs": main_rs, "Procfile": "web: ./target/release/worker --serve\n"})

# ── Ruby ───────────────────────────────────────────────────────────────────────────────────
fx("ruby-rails", {
    "Gemfile": 'source "https://rubygems.org"\n\ngem "rails", "~> 7.1"\ngem "pg"\ngem "puma"\n',
    "Gemfile.lock": "GEM\n",
    ".ruby-version": "3.3.4\n",
    "config.ru": "require_relative 'config/environment'\nrun Rails.application\n",
    "config/application.rb": "module Shop; end\n",
})
fx("ruby-rails-32", {
    "Gemfile": "source 'https://rubygems.org'\n\ngem 'rails', '~> 7.0'\ngem 'puma'\n",
    "Gemfile.lock": "GEM\n",
    ".ruby-version": "ruby-3.2.4\n",
    "config.ru": "run Rails.application\n",
})
fx("ruby-sinatra", {
    "Gemfile": 'source "https://rubygems.org"\n\ngem "sinatra"\ngem "puma"\ngem "rackup"\n',
    "config.ru": "require './app'\nrun Sinatra::Application\n",
    "app.rb": "require 'sinatra'\nget('/') { 'ok' }\n",
})
fx("ruby-rack", {"Gemfile": 'source "https://rubygems.org"\n\ngem "rack"\ngem "rackup"\n', "config.ru": "run ->(_env) { [200, {}, ['ok']] }\n", ".tool-versions": "ruby 3.3.1\n"})
fx("ruby-procfile", {"Gemfile": 'source "https://rubygems.org"\n\ngem "puma"\n', "Procfile": "web: bundle exec puma -p $PORT\n", "config.ru": "run ->(_e) { [200, {}, ['ok']] }\n"})

# ── PHP ────────────────────────────────────────────────────────────────────────────────────
fx("php-laravel", {
    "composer.json": json.dumps({"name": "acme/shop", "require": {"php": "^8.2", "laravel/framework": "^11.0"}}, indent=2) + "\n",
    "composer.lock": "{}\n",
    "artisan": "#!/usr/bin/env php\n<?php\n",
    "public/index.php": "<?php\n",
})
fx("php-laravel-81", {
    "composer.json": json.dumps({"name": "acme/old", "require": {"php": ">=8.1", "laravel/framework": "^10.0"}}, indent=2) + "\n",
    "artisan": "#!/usr/bin/env php\n<?php\n",
})
fx("php-public-index", {"composer.json": json.dumps({"name": "acme/site", "require": {"php": "^8.3"}}, indent=2) + "\n", "public/index.php": "<?php echo 'ok';\n"})
fx("php-plain-index", {"composer.json": json.dumps({"name": "acme/plain", "require": {}}, indent=2) + "\n", "index.php": "<?php echo 'ok';\n"})
fx("php-slim", {"composer.json": json.dumps({"name": "acme/slim", "require": {"php": "^8.2", "slim/slim": "^4.0"}}, indent=2) + "\n", "public/index.php": "<?php\n"})
fx("php-procfile", {"composer.json": json.dumps({"name": "acme/proc", "require": {"php": "^8.2"}}, indent=2) + "\n", "Procfile": "web: php -S 0.0.0.0:$PORT router.php\n", "router.php": "<?php\n"})

# ── Elixir ─────────────────────────────────────────────────────────────────────────────────
fx("elixir-phoenix", {
    "mix.exs": 'defmodule Shop.MixProject do\n  use Mix.Project\n  def project, do: [app: :shop, version: "0.1.0", deps: deps()]\n  defp deps do\n    [\n      {:phoenix, "~> 1.7"},\n      {:bandit, "~> 1.5"}\n    ]\n  end\nend\n',
    "mix.lock": "%{}\n",
    "lib/shop.ex": "defmodule Shop do\nend\n",
})
fx("elixir-plug", {
    "mix.exs": 'defmodule Api.MixProject do\n  use Mix.Project\n  def project, do: [app: :api, version: "0.1.0", deps: deps()]\n  defp deps, do: [{:plug_cowboy, "~> 2.7"}]\nend\n',
    "lib/api.ex": "defmodule Api do\nend\n",
})
fx("elixir-tool-versions", {
    "mix.exs": 'defmodule Svc.MixProject do\n  use Mix.Project\n  def project, do: [app: :svc, version: "0.1.0"]\nend\n',
    ".tool-versions": "elixir 1.16.3\nerlang 26.2\n",
    "lib/svc.ex": "defmodule Svc do\nend\n",
})
fx("elixir-phoenix-tool-versions", {
    "mix.exs": 'defmodule Web.MixProject do\n  use Mix.Project\n  def project, do: [app: :web, version: "0.1.0", deps: [{:phoenix, "~> 1.7"}]]\nend\n',
    ".tool-versions": "elixir 1.17.2\n",
})

# ── Deno ───────────────────────────────────────────────────────────────────────────────────
serve_ts = "Deno.serve({ port: Number(Deno.env.get('PORT') ?? 3000) }, () => new Response('ok'));\n"
fx("deno-task-start", {"deno.json": json.dumps({"tasks": {"start": "deno run --allow-net --allow-env main.ts"}}, indent=2) + "\n", "main.ts": serve_ts})
fx("deno-main-ts", {"deno.json": "{}\n", "main.ts": serve_ts})
fx("deno-server-ts", {"deno.json": json.dumps({"imports": {}}) + "\n", "server.ts": serve_ts})
fx("deno-build-task", {"deno.json": json.dumps({"tasks": {"build": "deno run -A build.ts", "start": "deno run -A main.ts"}}, indent=2) + "\n", "main.ts": serve_ts, "build.ts": "console.log('built');\n"})
fx("deno-tool-versions", {"deno.json": "{}\n", "main.ts": serve_ts, ".tool-versions": "deno 1.46.3\n"})


# ── More versions ──────────────────────────────────────────────────────────────────────────
fx("node-express-nvmrc-20", {"package.json": pkg("e20", {"start": "node server.js"}, {"express": "^4.19.2"}), "package-lock.json": LOCKS["npm"][1], ".nvmrc": "20\n", "server.js": servers["express"][1]})
fx("py-fastapi-poetry-311", {
    "pyproject.toml": '[tool.poetry]\nname = "api311"\nversion = "0.1.0"\ndescription = ""\nauthors = []\n\n[tool.poetry.dependencies]\npython = "^3.11"\nfastapi = "^0.111"\nuvicorn = "^0.30"\n',
    "poetry.lock": "# poetry lock\n", ".python-version": "3.11\n", "main.py": fastapi_app,
})
fx("ruby-sinatra-33", {"Gemfile": 'source "https://rubygems.org"\n\ngem "sinatra"\ngem "rackup"\n', "config.ru": "require './app'\nrun Sinatra::Application\n", "app.rb": "require 'sinatra'\n", ".ruby-version": "3.3.0\n"})
fx("php-public-index-84", {"composer.json": json.dumps({"name": "acme/site84", "require": {"php": "^8.4"}}, indent=2) + "\n", "public/index.php": "<?php\n"})
fx("deno-task-start-tool-versions", {"deno.json": json.dumps({"tasks": {"start": "deno run -A main.ts"}}) + "\n", "main.ts": serve_ts, ".tool-versions": "deno 2.0.6\n"})
fx("elixir-plug-tool-versions", {"mix.exs": 'defmodule P.MixProject do\n  use Mix.Project\n  def project, do: [app: :p, version: "0.1.0", deps: [{:plug_cowboy, "~> 2.7"}]]\nend\n', ".tool-versions": "elixir 1.15.8\n"})

# Write them (the directory is H11's own: replaced as a whole).
if os.path.isdir(ROOT):
    shutil.rmtree(ROOT)
for name, files in sorted(fixtures.items()):
    for path, text in files.items():
        full = os.path.join(ROOT, name, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with io.open(full, "w", encoding="utf-8", newline="\n") as f:
            f.write(text)
print(len(fixtures), "fixtures")
