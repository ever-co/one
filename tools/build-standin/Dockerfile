# The build step's stand-in for `builder-kubernetes`' executor conformance on the kube-sandbox
# (spec 032 / H11). It runs in the build pod in place of `ever-one-builder`, beside the real
# rootless BuildKit, and plays the script the test put in the job. Test infrastructure only:
# nothing here is linked into or shipped with Ever One. busybox is GPL-2.0, used as a tool.
FROM busybox:1.37.0@sha256:a7dbc319b1438115a207e11930dc4bb3e643dcb3ec0bdd694bb36cd8fad289ec
COPY standin.sh /standin.sh
ENTRYPOINT ["/bin/sh", "/standin.sh"]
