# ripht-php-protocol

[![Crates.io](https://img.shields.io/crates/v/ripht-php-protocol)](https://crates.io/crates/ripht-php-protocol)
[![docs.rs](https://docs.rs/ripht-php-protocol/badge.svg)](https://docs.rs/ripht-php-protocol)
![Status: Internal](https://img.shields.io/badge/status-internal-lightgrey)

**Versioned wire protocol between Ripht's HTTP host and its PHP workers: length-prefixed JSON, with bodies as raw bytes.**

> **Internal crate — no stability promise.** Application code should depend on [`ripht`](https://github.com/riphtstack/ripht). This crate is published only because `ripht-host` and `ripht-php-worker` depend on it.

---

## What crosses the wire

| Message family | Carries |
| --- | --- |
| **HTTP request frames** | Method, URI, headers, body, connection metadata, and script target |
| **Streamed response chunks** | Status, headers, incremental body frames, and end-of-response signals |
| **Worker-to-host calls** | Named RPC payloads, timeouts, and structured error codes for shared host state |
| **Control & trace reports** | Shutdown/drain commands, completion facts, and captured function traces |

This crate owns **only** versioned data types and byte framing—it does not execute PHP, spawn workers, serve HTTP, or depend on an async runtime.

---

## Requirements & license

Rust 1.96+. MIT licensed (see [`LICENSE`](https://github.com/riphtstack/ripht/blob/main/LICENSE)).
