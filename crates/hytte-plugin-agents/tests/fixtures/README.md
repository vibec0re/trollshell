# `host.sock` wire fixtures

One `HostResponse` JSON line per file, as `hive-c0re` writes it. The reducer
and golden tests read their rosters from here.

## Provenance

These are **derived from hyperhive's own source**, not recorded from a running
daemon: every field name, field order, `#[serde(default)]` and
`skip_serializing_if` was read off hyperhive `origin/main` and reproduced by
hand (`HostResponse` in `hive-host-sock/src/lib.rs`, `AgentStatusRow` in
`hive-sh4re/src/container.rs`). The PR that added them checked them against
verbatim copies of those crates: they decode, and the round trip through
hyperhive's own `Serialize` is byte-identical. A recording that differs from
these files is a finding, not a formatting nit.

## The files

| file                           | what it is                                             |
| ------------------------------ | ------------------------------------------------------ |
| `agent_status_grouped.json`    | three agents across two projects - the golden roster   |
| `agent_status_precedence.json` | one agent per §6.2 precedence row, plus `needs_update` |
| `agent_status_bad_name.json`   | a row whose name fails the §11 whitelist               |

The poll itself no longer reads `host.sock` (#1466), so the other `host.sock`
answers this directory used to hold (`List`, `Urls`, `Pending`, an empty or
refused answer, a daemon with a newer wire version) went with the fake socket
that served them. The wire mirror in `src/hive/` is still linked by the
companion window, which carries its own fixtures.

`view_*.txt` are render-tree goldens, not wire fixtures — see
`tests/view_golden.rs` for how to regenerate them.
