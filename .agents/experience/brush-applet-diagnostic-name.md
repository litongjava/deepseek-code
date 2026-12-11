---
name: brush-applet-diagnostic-name
description: Bundled uutils diagnostics use the applet process's argv[0], not the arguments passed to uumain.
---

## Symptom

`ls` and `cat` in Brush, and their `dcl applet` equivalents, reported missing files with a `dcl:` prefix. An invalid `QUOTING_STYLE` also made `ls` warn under the host name.

## Cause

Brush runs bundled commands as host-executable children. The applet registry already receives the right utility argument, but uucore caches the name from the OS argument list. The `ls` quoting-style warning reads the process's first argument directly, bypassing uucore's multicall name selection.

## Fix

Keep the host executable as the launched program and set its `argv[0]` to the registered utility name. When the public applet entry or a launcher cannot supply that name, re-enter the same executable with `Exec::arg0` before invoking the registry. Do not rewrite stderr or dispatch an applet solely because the binary was renamed.

## Verification

`cargo test --locked -p deepseek-code-cli --test tools_cli -- applet::` covers the direct and Brush paths, the `dir` alias, stdio, exit codes and the direct-argv warning. The `worker_sessions` filter `session_worker::brush_exec` checks stderr in an embedded Brush worker. On Linux, `dcl brush -c 'ls /nonexistent; cat /nonexistent'` produced one `ls:` line and one `cat:` line, matching direct applet invocations.
