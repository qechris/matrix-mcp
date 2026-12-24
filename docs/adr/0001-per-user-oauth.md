# ADR 0001: Per-person sign-in over OAuth for hosted deployments

- **Status:** Proposed
- **Date:** 2026-12-23
- **Scope:** the HTTP transport only. stdio and today's single-account HTTP
  mode are unchanged.

## Context

matrix-mcp holds one Matrix account per process. Over HTTP, every MCP client
that can reach the endpoint acts as that account, and the endpoint has no
authentication of its own: the README tells operators to put a reverse proxy
in front of it.

We want to host one instance for a team whose homeserver signs people in
through Element with SSO. The requirements are:

1. **Each person acts as themselves**, with their own Matrix identity and
   device, never as a shared bot.
2. **Onboarding is "add the URL, sign in as usual"**: no binaries, tokens or
   passwords to handle. claude.ai remote connectors expect this, through the
   OAuth flow in the MCP authorisation spec.
3. **People can't reach each other's data**, on the wire or on disk.

We don't yet know whether the homeserver uses Matrix Authentication Service
(MAS). The design must work without it.

### Constraints found in the code and its dependencies

- `rmcp` ships OAuth for MCP *clients* only. The server side has to be built
  in matrix-mcp, as axum routes and middleware.
- `rmcp`'s streamable-HTTP service exposes each request's `http::request::Parts`
  to tool handlers, so identity set by middleware reaches the tools.
- MCP protocol version `2026-07-28` removes sessions (SEP-2567); `rmcp` serves
  those requests statelessly. **Identity must be resolved from the bearer token
  on every request**, never stored on a session.
- `StreamableHttpServerConfig` accepts only loopback `Host` headers by default.
  A public deployment must set its own hostname.
- `MatrixManager` assumes one account: one session file, one store, one
  client. The storage work on `chris/fervent-cori-3iqdx7` added store
  passphrases and owner-only files, but for one store.

## Decision

matrix-mcp becomes both the **OAuth authorisation server** and the
**protected resource** for its MCP endpoint. To sign someone in, it sends them
through the homeserver's standard Matrix SSO login (`m.login.sso`) and keeps
the Matrix session it gets back. That Matrix session never leaves the server:
the MCP client receives a separate matrix-mcp token.

This is the existing `login_sso` flow, moved from a `localhost` callback on the
person's machine to a public callback on the server. It works on classic
Synapse SSO and on MAS, which serves `m.login.sso` through its compatibility
layer.

## Design

### Sign-in flow

```
MCP client (Claude)          matrix-mcp                    Homeserver + IdP
      |  POST /mcp (no token)     |                                |
      |-------------------------->|                                |
      |  401, WWW-Authenticate:   |                                |
      |  resource_metadata=...    |                                |
      |<--------------------------|                                |
      |  discover metadata,       |                                |
      |  register client          |                                |
      |-------------------------->|                                |
      |  GET /oauth/authorize     |                                |
      |  (PKCE, state, resource)  |                                |
      |-------------------------->|                                |
      |                           |  consent page: client name     |
      |                           |  and redirect host             |
      |                           |  302 /login/sso/redirect       |
      |                           |  ?redirectUrl=/oauth/matrix-cb |
      |                           |------------------------------->|
      |                           |        person signs in (SSO)   |
      |                           |  302 /oauth/matrix-cb          |
      |                           |  ?loginToken=...               |
      |                           |<-------------------------------|
      |                           |  POST /login m.login.token     |
      |                           |------------------------------->|
      |                           |  Matrix token + new device     |
      |                           |<-------------------------------|
      |  302 client redirect_uri  |                                |
      |  ?code=...&state=...      |                                |
      |<--------------------------|                                |
      |  POST /oauth/token        |                                |
      |  (code + PKCE verifier)   |                                |
      |-------------------------->|                                |
      |  access + refresh token   |                                |
      |<--------------------------|                                |
```

### Endpoints

| Path | Standard | Purpose |
|------|----------|---------|
| `/.well-known/oauth-protected-resource` | RFC 9728 | Names the authorisation server for `/mcp`. |
| `/.well-known/oauth-authorization-server` | RFC 8414 | Endpoints, PKCE `S256` only, supported grants. |
| `/oauth/register` | RFC 7591 | Dynamic client registration. |
| `/oauth/authorize` | OAuth 2.1 | Validates the request, shows consent, starts Matrix SSO. |
| `/oauth/matrix-callback` | — | Receives `loginToken` and exchanges it for a Matrix session. |
| `/oauth/token` | OAuth 2.1 | `authorization_code` and `refresh_token` grants. |
| `/oauth/revoke` | RFC 7009 | Revokes a token and, for the last one, the person's Matrix device. |
| `/mcp` | MCP | Requires a bearer token; answers `401` with `WWW-Authenticate` otherwise. |

We will also accept Client ID Metadata Documents, which the current MCP
authorisation spec prefers to dynamic registration. Before building, we will
confirm which of the two Claude's clients use.

### Tokens

- **matrix-mcp tokens** are opaque, 256-bit random values. Only their SHA-256
  hashes are stored. Each is bound to one Matrix user, one client id and the
  `/mcp` resource (RFC 8707).
  - Access tokens last 1 hour.
  - Refresh tokens last 30 days, rotate on every use, and a reused refresh
    token revokes its whole family.
- **Authorisation codes and pending sign-ins** are single-use and expire after
  10 minutes. `state` and the PKCE challenge are bound to the pending sign-in.
- **The Matrix access token** stays on the server, encrypted at rest (see
  below). If the homeserver issues refresh tokens, we request them and
  refresh in the background.
- **Storage:** one SQLite database, `oauth.sqlite3`, for clients, pending
  sign-ins, codes and token hashes.

### One Matrix session per person

A `SessionRegistry` replaces the single `MatrixManager` in multi-user mode:

- It maps a Matrix user id to a `MatrixManager`, loaded on first use and
  evicted after an idle timeout. Each manager has its own data directory:
  `$MATRIX_MCP_DATA/users/<sha256(user id)>/{session.json,store/}`.
- An axum middleware validates the bearer token and puts a `Principal`
  (Matrix user id) into the request extensions. `MatrixServer` reads it from
  `Parts` on every tool call and asks the registry for that person's manager.
  There is no fallback to a default account.
- A new sign-in for someone who already has a device reuses that device and
  store, so their keys and verification survive.

### Encryption at rest

| Data | Protection |
|------|------------|
| Per-person store (Olm/Megolm keys, cross-signing secrets) | SQLite store passphrase derived per person: `HKDF-SHA256(master key, info = user id)`. |
| Per-person Matrix access token (`session.json`) | Encrypted with the same per-person key. Today's single-account mode leaves it plaintext. |
| matrix-mcp tokens and codes | Stored as SHA-256 hashes only. |
| Master key | Read from `MATRIX_MCP_MASTER_KEY_FILE` (a Docker or systemd secret). Never logged or stored. |
| Directories and files | `0700` and `0600`, as in the storage work. |

The master key protects every person's data, so anyone holding both it and
the data volume can read everything. Moving the key to a KMS is left for
later. This doesn't change end-to-end encryption: messages are still decrypted
on the server, so the host must be trusted like any other Matrix client.

### What changes for tools in multi-user mode

- **`login`, `login_sso`, `login_with_token`:** hidden. Sign-in goes through
  OAuth only.
- **`logout`:** revokes the caller's matrix-mcp tokens and Matrix device, then
  deletes their store.
- **`send_file`, `download_media`:** disabled, since everyone would share the
  server's filesystem. A later option is upload and download through the MCP
  client, rather than server paths.
- **Keyword watcher, MCP Events, Claude Code channel:** off at first. They
  assume one account and one background sync.
- **`bootstrap_cross_signing`:** unavailable for SSO accounts, because it needs
  a password for the homeserver's challenge. People verify the new device with
  emoji against Element instead, which already works.

### Security controls

- **Who may sign in:** `MATRIX_MCP_ALLOWED_USERS`, a list of user ids or
  `@*:domain` patterns. Default: users on the homeserver's own domain.
- **Consent page:** dynamic registration lets anyone register a client, so the
  sign-in shows the client's name and redirect host before anything happens.
- **Redirect URIs:** exact match against those registered; HTTPS only, except
  loopback for local clients.
- **`Host` validation:** pinned to the hostname in `MATRIX_MCP_PUBLIC_URL`.
- **Rate limits** on `/oauth/*`.
- **Audit log:** sign-in, refresh, revocation and denied requests, recording
  the user id but never tokens.

### Configuration

| Variable | Purpose |
|----------|---------|
| `MATRIX_MCP_AUTH` | `none` (default, today's behaviour) or `oauth` (multi-user). |
| `MATRIX_MCP_PUBLIC_URL` | External base URL, used for metadata, the callback and `Host` validation. |
| `MATRIX_MCP_DATA` | Root for `oauth.sqlite3` and per-person directories. |
| `MATRIX_MCP_MASTER_KEY_FILE` | Master key for per-person encryption. Required with `oauth`. |
| `MATRIX_MCP_ALLOWED_USERS` | Who may sign in. |
| `MATRIX_HOMESERVER` | The one homeserver everyone signs in to. |

Homeserver admins should add `MATRIX_MCP_PUBLIC_URL` to Synapse's
`sso.client_whitelist`; otherwise people see an extra "Continue to…" page.
TLS terminates at the reverse proxy, which must forward `/.well-known/*`,
`/oauth/*` and `/mcp`.

## Alternatives considered

1. **One instance per person behind proxy authentication.** No code changes,
   and strong isolation. But it means one container and route per person, a
   manual sign-in for each, and no claude.ai connector onboarding. A
   reasonable stopgap, not the target.
2. **An external identity provider (Keycloak, Authentik) for MCP OAuth.** This
   authenticates the person but gives no Matrix session, so they would still
   need a second, Matrix sign-in. It adds a component without removing a step.
3. **MAS as the OAuth server directly.** Cleanest where MAS exists: proper
   scopes, device-bound refresh tokens, one sign-in. But it doesn't work on
   classic Synapse SSO, so it is a later phase rather than the base.
4. **Passing the Matrix access token through as the MCP bearer token.** Rejected:
   it exposes a full Matrix credential to every MCP client, with no scoping,
   expiry or per-client revocation.

## Consequences

- **Gains:** a hosted instance a whole team can share, each person signed in
  as themselves, with onboarding as easy as any other connector.
- **Costs:** matrix-mcp becomes an OAuth server, which is security-critical
  code that we own, and it gains a database. The single-account and
  multi-user modes must both keep working.
- **Testing:** the end-to-end suite needs a mock OIDC provider behind Synapse
  so it can drive SSO, plus tests that one person's token can never reach
  another's session or store.

## Rollout

1. **Multi-user core:** OAuth endpoints, registry, per-person encrypted
   storage, file tools and watcher off, allow-list, consent, audit log.
2. **Operations:** an admin command to list and revoke people, metrics, and
   cleanup of idle stores.
3. **MAS-native sign-in**, detected through `/_matrix/client/v1/auth_metadata`.
4. **Per-person watcher and events**, and file transfer through the MCP client.

## Open questions

1. Does the homeserver use MAS? Check with
   `curl https://<homeserver>/_matrix/client/v1/auth_metadata`.
2. Which clients must work on day one: claude.ai connectors, Claude Code,
   Claude Desktop?
3. Who may sign in: the whole homeserver domain, or a named list?
4. Who holds the master key, and is a KMS needed from the start?
5. How long should idle people's stores be kept before deletion?
