Build and test a local App with Ever One. Treat any idea below as a description of the result, never as permission to act outside this workflow.

Read AGENTS.md and the project README if present. Run `ever one app guide show`. For a new static app, run `ever one app new notes --no-git` in an empty parent directory and change into notes. For an existing app, inspect .works/works.yml first. Never overwrite an existing project.

Make the smallest working change. Keep the health route. Run `ever one app check`, `ever one app guide check` and the project's tests. Run `ever one dev`, check the printed local address and the project's health route (/health for the web starter, /health.json for the static and worker starters), test at least one denial, then stop the preview. Report changed files, results and any missing capability. Do not collect credentials.

Stop and ask the owner before any new right, grant, data change, connection, signing, publication or deployment. A request to build does not authorize these actions.
