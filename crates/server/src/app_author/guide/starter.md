# Working on this App

Read the [project overview](README.md) and [App document](.works/works.yml) first. Use `ever one app guide show` for the installed CLI's offline guidance. Run `ever one app guide write` to save a local copy. Prefer the installed SDK's own guidance for its APIs.

## Local workflow

1. Run `ever one app check` and `ever one app guide check`.
2. Edit the output named by the document. For the static starter, use `public/index.html`. For the worker, use `dist/index.js`.
3. Run `ever one dev`. Check the printed address, `/health.json`, reload and a refused request. Stop with Ctrl+C.

## Five rules

- Verify identity through the gateway. Never trust a role from a request body.
- Ask the owner before adding rights, changing access or connecting services.
- Test migrations on disposable data and keep the previous version compatible.
- Keep secrets out of the repository, browser files, command output and release.
- Run the app's tests and local checks after edits. Report what passed and what is blocked.

Stop before signing, publishing or deploying. Only the owner can approve those steps.
