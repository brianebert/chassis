# Agent instructions for this repo

This is `chassis`: a peer-to-peer application runtime, not a conventional
client/server web service. If you're asked to build or modify a program
that *runs on* chassis - a site it serves, a script that talks to its
HTTP API - read `API.md` before writing any client code against it. It
covers the architecture, ready-made patterns, known gotchas, and the full
route table. If the program stores data (posts, votes, chat,
settings, anything visitors write), also read `APP-DATA.md`: where data
goes depends on which chassis can write it, and the wrong choice works for
the owner and fails for everyone else. For tables and SQL, `FAUXQL.md`
describes fauxql, a small SQL layer in `clients/fauxql/fauxql.js`.

If you're working on chassis itself (this codebase, the Rust binary),
read `README.md` for the layout and `HARDENING.md` for the trust model
before changing anything that touches access.

The single most important fact, if you read nothing else: write access to
a document is a property of which chassis instance is serving the
request, not of any credential the caller presents. There is no API key
or auth header to look for.
