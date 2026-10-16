# Agent instructions for this repo

This is `chassis`: a peer-to-peer application runtime, not a conventional
client/server web service. If you're asked to build or modify a program
that *runs on* chassis - a site it serves, a script that talks to its
HTTP API - read `API.md` before writing any client code against it. It
covers the architecture, ready-made patterns, known gotchas, and the full
route table.

If you're working on chassis itself (this codebase, the Rust binary),
`RESTART_CHECKLIST.md` is the operator's reference for its API and for
restarting a running sidecar without silently breaking live sync.

The single most important fact, if you read nothing else: write access to
a document is a property of which chassis instance is serving the
request, not of any credential the caller presents. There is no API key
or auth header to look for.
