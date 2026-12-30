# ADR-007: Auth Middleware Architecture

- **Status:** Accepted
- **Date:** 2026-04-11

## Context

turul-a2a v0.1 hardcodes `DEFAULT_OWNER = "anonymous"` in all handlers. The A2A proto defines `security_schemes` and `security_requirements` on `AgentCard`, and `security_requirements` on `AgentSkill`. Deployments need JWT validation, but turul-a2a must remain usable by anyone without coupling to a particular identity provider.

The turul-mcp-framework provides a reference pattern: generic middleware trait in the server crate, optional auth crate with JWT validator, middleware wired via builder.

## Decision

### 1. Transport-Level Auth via Tower Layer

Auth middleware runs as a Tower layer wrapping the axum Router. It intercepts raw HTTP requests BEFORE any handler or JSON-RPC dispatch. Auth failures produce HTTP 401/403 responses directly — never JSON-RPC error objects, never `A2aError` variants.

- `/.well-known/agent-card.json` is excluded from auth (public discovery).
- `/extendedAgentCard` requires authentication: gated on `ctx.identity.is_authenticated()`, not on claims presence. API key callers (no claims) are valid authenticated callers.
- `A2aError::Unauthenticated` is removed. If a request passes the Tower layer, it is authenticated (or no auth is configured). Handlers do not make auth decisions.

### 2. A2aMiddleware Trait and SecurityContribution

The `A2aMiddleware` trait lives in the `turul-a2a` server crate. Each middleware returns a `SecurityContribution` with both scheme definitions and requirement groups:

```rust
pub struct SecurityContribution {
    pub schemes: Vec<(String, SecurityScheme)>,
    pub requirements: Vec<SecurityRequirement>,
}
```

Middleware contributions are merged at `build()` time and auto-populated into the AgentCard.

**Merge rules:**
- `AnyOfMiddleware`: children's requirements become separate entries (OR semantics)
- Stacked middleware: Cartesian product of requirements (AND semantics), scopes unioned within same scheme
- Same scheme name + semantically equivalent definition: silent dedup
- Same scheme name + different definition: **configuration error at `build()` time** (not a warning)

Semantic equality compares normalized structured values (sorted/deduped scope lists, field-by-field), not serialized bytes.

### 3. Principal Extraction

Both Bearer and API key paths enforce non-empty owner identity symmetrically:
- Bearer: extracts configurable claim (default `sub`). Rejects empty, missing, or whitespace-only values.
- API key: `ApiKeyMiddleware` rejects `Some("")` from lookup. `None` = invalid key.

`AuthIdentity` is an enum, not a struct with a sentinel string:

```rust
pub enum AuthIdentity {
    Anonymous,
    Authenticated {
        owner: String,
        claims: Option<serde_json::Value>,
    },
}

impl AuthIdentity {
    pub fn is_authenticated(&self) -> bool {
        matches!(self, Self::Authenticated { .. })
    }

    pub fn owner(&self) -> &str {
        match self {
            Self::Anonymous => "anonymous",
            Self::Authenticated { owner, .. } => owner,
        }
    }
}
```

Authentication state is a type-level distinction, not a magic string comparison. A principal whose identifier is literally `"anonymous"` is `Authenticated { owner: "anonymous", .. }` — correctly treated as authenticated. The `owner()` method returns the string for storage calls, but auth decisions use `is_authenticated()`.

### 4. AnyOfMiddleware Failure Precedence

When all children fail: Internal short-circuits (fatal), then Forbidden(403) > HttpChallenge(401+WWW-Authenticate) > Unauthenticated(401). Ties broken by registration order. Exactly one error is selected; its kind alone determines the single `WWW-Authenticate` challenge, built at the transport boundary (ADR-016). Child challenges are never merged.

### 5. JWT Validator

Originally a local workspace crate; now consumed as the published `turul-jwt-validator` crate. Design sourced from `turul-mcp-oauth::jwt` (read-only reference). Accepts RS256 and ES256 by default (`with_algorithms` selects others), JWKS caching, kid-miss refetch. Minimum version 0.4: a token with no `aud` claim, or no `iss` claim when an issuer is configured, is rejected (`BearerMiddleware` answers 401 `invalid_token`); versions before 0.3.5 accepted it. Tokens with an unknown or malformed `crit`, or with `b64: false`, are also rejected (RFC 7515 §4.1.11), and JWKS keys whose `alg` is unsupported or contradicts `kty`/`crv` are skipped. `BearerMiddleware::new` takes `Arc<JwtValidator>`, so the validator is a public dependency: a breaking validator release is a breaking `turul-a2a-auth` release.

The crypto backend is a `turul-a2a-auth` feature: `aws_lc_rs` (default) or `rust_crypto`, each forwarding to the validator feature of the same name; enabling neither is a compile error. `jsonwebtoken` selects a backend by itself only when exactly one is enabled; an application whose graph enables both must install a `CryptoProvider` before the first validation, or that validation panics.

**Provenance note:** This crate's design originates from `turul-mcp-framework/crates/turul-mcp-oauth/src/jwt.rs`. It is now the published crate that both frameworks depend on.

### 6. AWS Lambda Deployment Path

The Tower auth layer wraps the axum Router. Since the planned `turul-a2a-aws-lambda` adapter (deferred to v0.2+) converts Lambda events to axum-compatible requests and runs them through the same Router, the auth middleware applies identically to Lambda deployments without a separate auth implementation.

If Lambda uses API Gateway authorizers instead of (or in addition to) application-level auth, that is a Lambda adapter concern — the authorizer result would be mapped into `AuthIdentity::Authenticated` by the adapter before reaching the Router. This mapping is the responsibility of the future Lambda adapter crate, not this auth middleware.

### 7. v0.2 Auth Scope

- **Implemented:** Agent-level `security_schemes` and `security_requirements` from middleware. Bearer/JWT and API Key. Principal extraction with configurable claim.
- **Deferred:** Skill-level `security_requirements` (proto `AgentSkill.security_requirements`). mTLS. OIDC-specific discovery (uses generic JWT path).

## Consequences

- An identity provider is configuration (JWKS URI + issuer + audience), not a code dependency.
- Any A2A consumer can implement `A2aMiddleware` for custom auth.
- Existing 202 tests pass unchanged (empty middleware stack = anonymous access).
- AgentCard always reflects actual auth configuration — scheme definitions match enforcement.
- No transport auth leaks into the protocol error model.
- JWT validation is owned by the published `turul-jwt-validator` crate; its security fixes reach adopters through that crate's releases.

## Revision log

- **2026-10-22** — §4: ADR-016 superseded merging `WWW-Authenticate` headers from every failing `HttpChallenge` child with precedence selection — one error is selected and the transport builds its single challenge from the selected kind. Text updated to what ships. §5: the validator is the published `turul-jwt-validator` crate, not a workspace member.
- **2026-10-23** — Context and Consequences restated without naming a specific identity provider. No contract change.
- **2026-11-18** — §5: `turul-jwt-validator` minimum raised to 0.3.5, which rejects tokens missing `aud` (or `iss` when an issuer is configured); `turul-a2a-auth` tests pin both cases.
- **2026-12-29** — §5: `turul-jwt-validator` minimum raised to 0.4 (`crit`/`b64` enforcement, JWKS key consistency). Backend features `aws_lc_rs` (default) and `rust_crypto` added. Recorded that the validator is a public dependency and that enabling both crypto backends needs an installed provider. Consequences: the validator is no longer described as a local fork, and the provenance note records that it is shared.
