# Claude TLS fingerprint — status

Current profile: `bun-1.4.4-claude-2.1.316` (JA3/JA4 below). History, oldest first (original
baseline 2026-10-13: Claude Code 2.1.296 / Bun 1.4.3):

Verified 2026-10-14: Claude Code **2.1.299** (still Bun 1.4.3) re-sampled; JA3 / JA4 / peetprint match the 2.1.296 baseline — no TLS constant changes needed.

Verified 2026-10-18: Claude Code **2.1.303** (embedded Bun string **1.4.4**) — local ClientHello / JA3 inputs and HTTP messages still match the 2.1.296 baseline; no TLS constant changes. Full peetprint pending public Bun 1.4.4 peet package.

Updated 2026-11-01: Claude Code **2.1.316** (Bun 1.4.4) local ClientHello re-sample shows sigalgs gained
`ed25519` (0x0807) + `ecdsa_secp521r1_sha512` (0x0603) after `rsa_pkcs1_sha512` (already present in
2.1.312; the 2.1.303 check above missed it — raw Hello was +4 bytes). JA3 unchanged; JA4 part c moved
`6a3d802a7139` → `7f527383e249`. Lane sigalgs + profile bumped to `bun-1.4.4-claude-2.1.316`; local
ClientHello probe of the lane matches the 2.1.316 sample field-for-field (no live peet run).

Checked 2026-11-09: Claude Code **2.1.318** local ClientHello sample (`20261104T0859`) has the same JA3
`1523504b38f0fae0d881d4b6554aac1b` / JA4 `t13d1713h1_5b57614c22b0_7f527383e249`; the installed
**2.1.319** binary embeds the same `Bun v1.4.4` (no new ClientHello sample). No TLS constant changes;
profile stays `bun-1.4.4-claude-2.1.316`. Default Claude UA bumped to `claude-cli/2.1.319`.

Checked 2026-11-09: the installed Claude Code **2.1.321** binary embeds the same `Bun v1.4.4` (binary
string check only; no new ClientHello sample). No TLS constant or default UA changes.

## Goal

Match Claude Code 2.1.316 ClientHello:

- JA3 hash `1523504b38f0fae0d881d4b6554aac1b`
- JA4 `t13d1713h1_5b57614c22b0_7f527383e249`
- HTTP/1.1 only (ALPN `http/1.1`)

## Current solution (wreq / BoringSSL)

The Bun TLS profile (`crate::upstream::backend::bun`) uses **wreq 0.16 + BoringSSL (`btls`)** with a hand-tuned `TlsOptions`
spec from the sampler peet JSON (cipher list, curves, sigalgs, key shares, extension
order, GREASE off, OCSP + SCT on, ALPN `http/1.1` only).

Lane selection (`crate::upstream::policy`): `protocol: anthropic_official` always uses Bun (pool key
`(Bun, proxy, no_redirect=true)`, no UA/header scrub, no stale retry); `protocol: claude` to
`https://api.anthropic.com` (port empty/443, case-insensitive host) uses Bun; any provider can opt in or out
with `tls_profile: bun | default`. Everything else, including third-party Claude relays, uses the Default
profile (**reqwest + rustls**, ALPN h2 + http/1.1).

Module layout: this directory holds only the sampled profile (`profile.rs` + vendored JSON). The client
builder lives in `upstream/backend/bun.rs`; a wreq/btls upgrade (e.g. ML-DSA sigalgs) touches only
`backend/bun.rs`, `profile.rs` and Cargo. Offline baselines: `scripts/check_fingerprints.sh` runs
`tests/claude_fp_loopback.rs` (Bun) and `tests/default_fp_loopback.rs` (Default: JA4
`t13d1011h2_61a7ad8aa9b6_0d308c48d2a3`, JA3 pinned with extensions sorted because rustls randomizes order).

## Acceptance

`cargo run -p ccextra-server --example peet_fp` must print matching `ja3_hash` and JA4 with `h1`.

## Live peet spike (wreq lane, 2026-10-13, against the 2.1.296 baseline)

| Field | Result |
|-------|--------|
| http_version | **HTTP/1.1** (match) |
| ja3_hash | `1523504b38f0fae0d881d4b6554aac1b` (**match**) |
| ja4 | `t13d1713h1_5b57614c22b0_6a3d802a7139` (**match**) |

Stock rustls CryptoProvider nudge could not advertise CBC/RSA suites or Bun extension
order; that path was removed in favor of wreq/BoringSSL.

Refresh the vendored profile from the local `claude-tls-fp-sampler` baselines when
Claude Code upgrades (see that tool's README / `sample.sh`).

## HTTP Accept-Encoding (L7)

Claude passthrough keeps inbound `Accept-Encoding`, or fills `gzip, deflate, br, zstd`
(CLI/CPA). `anthropic_official` also forwards inbound `Accept-Encoding` verbatim but fills
nothing (when absent, wreq's decoder sends `zstd,gzip,deflate,br`). Both the Bun (wreq) and Default (reqwest) profiles enable
gzip/brotli/deflate/zstd auto-decompress so SSE/JSON stay readable.

