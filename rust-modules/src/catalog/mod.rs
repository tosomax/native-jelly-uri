//! Typed catalog facade — Plex-shaped DTOs (`ratingKey`, `MediaContainer`, hub ids) over Jellyfin.
//!
//! Screens, stores and the player speak `catalog::Client`. Live traffic is implemented in `crate::jf`
//! and converted into these types. Field names stay for the screenshot/replay contract; they are
//! not a Plex protocol. Percent-encoding (`urlenc_str`) and the origin-aware HTTP(S) transport
//! (`crate::http`) are centralised in `client.rs`. Response bodies deserialize into `serde` DTOs
//! (`models.rs`).
//!
//! `catalog::install` is called at boot after Jellyfin sign-in (`app.rs`, `screens/jf_login.rs`);
//! the read layer (`catalog_fetch`/`metadata`/`posters`/`detail`) and the playback layer (`route.rs`)
//! go through `client()`.
#![allow(dead_code)]

mod client;
#[cfg(test)]
pub(crate) mod rendezvous_test_support;
pub(crate) mod identity; // ONE device identity (product/version/device) reported to the catalog server
mod models;
mod params;
// WHICH servers exist and which one is current. `client()`/`client_opt()` live here now (they
// mean "the current server"); `client.rs` is just the type. See its module doc for why the hot
// path is an atomic pointer table rather than a lock.
mod servers;

// Op files below only add `impl Client { … }` blocks (Rust allows multiple impls of one
// type across a crate) — declared here so those methods compile onto `Client`.
mod hubs;
mod library;
pub(crate) mod collections;
/// The one client-side hub-title override rule (issue #12): shared by Home's whole-catalog merge
/// (`crate::catalog_fetch`) and a library's own `/hubs/sections/{id}` shelves (`crate::browse::section_hubs`)
/// so neither reimplements or drifts from the other's id table.
pub(crate) mod hub_title;
/// Whole-file text subtitles are bounded before transport allocation and parsing.
pub(crate) const SIDECAR_MAX_BYTES: usize = 4 * 1024 * 1024;
/// A whole bitmap-subtitle stream fetched RAW (`Stream.pgs` for the URI lane's PGS
/// overlay): a feature film's PGS track measured 27 MB on a live server
/// (2,718 display sets), so the text sidecar cap above cannot carry it. 64 MiB is the
/// dedicated bound for the raw path only — never applied to text sidecars.
pub(crate) const SUBTITLE_STREAM_RAW_MAX_BYTES: usize = 64 * 1024 * 1024;
mod timeline;
pub(crate) mod capabilities; // what this client plays: device decoders ∩ pipeline limits, beneath the DeviceProfile
mod transcoder;

// The server's self-description (version + Plex Pass tristate), refreshed by `install` on every
// session path. pub(crate) because it is a DIAGNOSTICS surface with readers outside this layer
// (`app::diagnostics`, `player::error_shape`) — and deliberately nothing else: see its module doc for
// why subscription state must never become a routing input.
pub(crate) mod serverinfo;

// The plex.tv ACCOUNT surface (login/discovery/home-users) — a separate service from the PMS
// `Client` above (own host + HTTPS transport), so it's its own `AccountClient`, not an `impl`.
// pub(crate): the login/boot code (app.rs) + the UI screens construct these directly.
pub(crate) mod account;
pub(crate) mod languages;
pub(crate) mod session;

// WHERE a server is, as one value: scheme + host + port, parsed from a URL and never assembled
// from an address. The type every layer below the transport passes instead of a bare
// `(host, port)` pair — read its module doc before adding a call site, in particular the bracket
// invariant that keeps `host()` (the resolver's node) and `authority()` (URL serialization) from
// being confused for one another.
pub(crate) mod origin;

// Which of a server's advertised addresses are worth dialling, and in what order. PURE policy over
// an `account::Resource` — no socket, no thread — so the rules that decide reachability are gradeable
// on the host, which is the only tier that can grade them at all: the failures they prevent are an
// 8-second timeout and a probe that answers as the wrong machine.
pub(crate) mod probe;

// **May a credential go to this origin** — the one authority every credential consumer asks, and
// the consented, network- and identity-bound plaintext grants behind its answer (see its doc).
pub(crate) mod grant;

// Which libraries feed Home, PER PROFILE. Pure policy over the section table and one profile's
// persisted answer — no store, no screen — so the household default, the recorded answer and the
// never-empty floor are graded on the host rather than observed on a television.
pub(crate) mod pins;

// The plex.tv METADATA PROVIDER (`discover.provider.plex.tv`) — a third service, but one that
// shares the account API's transport + identity headers exactly, so it only adds an
// `impl AccountClient` block (same pattern as the PMS op files above).
pub(crate) mod discover;

// The hub fetch's backoff ladder and the advisory "re-discover this server's endpoint" request —
// shared by `grant`'s upgrade retry here and by the data layer (`pms`, `stores`), which re-export
// them under their historical names.
pub(crate) mod retry;

// The re-exports are the public surface the call sites import.
pub(crate) use client::ArtFetch;
pub(crate) use client::JsonDeadlineOutcome;
// The one percent-encoder (RFC 3986 unreserved passthrough) — see its doc.
pub(crate) use client::urlenc_str;
// The one link/IP ⇄ u8 encode/decode pair — shared by `Client`'s own atomics and
// `player::report`'s packed attempt snapshot, so the two never keep a private copy each.
pub(crate) use client::{decode_ip, decode_link, encode_ip, encode_link};
#[allow(unused_imports)]
pub use client::{Client, IpVersion, StreamUrl};
// WHERE a server is, as one value. `Origin` is what `register_origin`/`install` take and what a
// `Client` carries; `Scheme` is re-exported beside it because `dev::DevServer` deserializes one
// straight out of the `nativejelly-servers` trigger.
#[allow(unused_imports)]
pub use origin::{plex_direct_literal, url_host, CredentialPolicy, Origin, ResolvePin, Scheme};
// The registry surface. `client`/`client_opt`/`install` keep the exact signatures they had as
// singleton accessors, so every call site outside `plex/` reads unchanged; `client_for`,
// `register`, `set_current` and `ServerId` are the multi-server additions.
#[allow(unused_imports)]
pub use servers::{
    client, client_for, client_opt, commit_if_current, commit_reachability_if_current,
    count as server_count, current as current_server, describe as describe_server,
    describe_name as describe_server_name, facts as server_facts, ids as server_ids, install,
    facts_gen as server_facts_gen, is_household, owner_credit,
    probe_result as server_probe_result, publish_probe_result, register,
    roster_gen as server_roster_gen, same_item, set_current, Grant, GrantEvidence,
    ServerFacts,
    ServerId, MAX_SERVERS,
};
// Sign-out. `pub(crate)` like the function itself: retiring the whole table is `auth::sign_out`'s
// to call and nothing else's — a caller that merely wants to stop using a server wants
// `set_current`, and one that wants to forget a share wants plex.tv to stop granting it.
#[allow(unused_imports)]
pub(crate) use servers::{finish_profile_switch, finish_roster_refresh, id_of_machine, revoke_before_foreign_retoken, revoke_all, revoke_for_profile_switch};
// The registry as a TEST FIXTURE, for suites outside this module (`route.rs` grades which server a
// `/:/timeline` POST reaches). `register_for_test` skips the `session::load` the public `register`
// does — that call mints and PERSISTS a device uuid, which a host test has no business writing —
// and `reset_servers_for_test` is what keeps the table a per-test fixture instead of a growing
// process-global holding clients whose loopback ports closed when their test returned. Both must be
// called under `nj_base::testlock::serial`.
#[allow(unused_imports)]
pub use models::*;
#[allow(unused_imports)]
pub use params::*;
#[cfg(test)]
pub(crate) use servers::{
    register_pinned_with_client_id_and_policy, register_with_client_id as register_for_test,
    reset_for_test as reset_servers_for_test, write_held_for_test,
};
// Only reached from `auth::register_observed_origin`'s `#[cfg(test)]` arm and from test files, so
// a plain `cargo check --lib` (which builds no test code at all) sees no caller.
#[allow(unused_imports)]
pub(crate) use servers::register_pinned_with_client_id;

/// Evidence from the authenticated admission request made when an identity winner is considered
/// for primary. Reaching `/identity` proves the machine; this proves the exact per-(profile,
/// machine) token can browse it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EndpointAdmission {
    Usable,
    Refused(i32),
    Http(i32),
    Timeout,
    Transport,
    InsecureOnly,
    Malformed,
}

fn classify_endpoint_response(status: i32, parsed: bool) -> EndpointAdmission {
    if matches!(status, 401 | 403) {
        EndpointAdmission::Refused(status)
    } else if !(200..300).contains(&status) {
        EndpointAdmission::Http(status)
    } else if parsed {
        EndpointAdmission::Usable
    } else {
        EndpointAdmission::Malformed
    }
}

#[cfg(test)]
pub(crate) fn endpoint_admission_from_reply(status: i32, body: &[u8]) -> EndpointAdmission {
    classify_endpoint_response(status, serde_json::from_slice::<models::Envelope>(body).is_ok())
}

/// Validate a freshly reached source with `GET /library/sections`, using the source's own token,
/// origin and resolve pin through the ordinary PMS client/transport boundary.
pub(crate) fn admit_source_until(source: &session::SourceRef, client_id: &str,
    overall_deadline: std::time::Instant) -> EndpointAdmission {
    let Some(origin) = source.origin() else { return EndpointAdmission::Transport };
    if !grant::credential_allowed_for(&source.machine_id, &origin) {
        return EndpointAdmission::InsecureOnly;
    }
    let client = Client::new(ServerId::UNSET, &source.machine_id, origin, &source.token, client_id)
        .with_resolve_pin(source.resolve_pin());
    let now = std::time::Instant::now();
    if now >= overall_deadline { return EndpointAdmission::Timeout; }
    let attempt_budget = if source.tier == Some(probe::Location::Local) {
        std::time::Duration::from_secs(5)
    } else {
        std::time::Duration::from_secs(10)
    };
    let deadline = now
        .checked_add(attempt_budget)
        .unwrap_or(overall_deadline)
        .min(overall_deadline);
    if let Some(j) = client.jf() {
        return match j.status("/Users/Me", crate::http::Method::Get, None) {
            Some(status) => classify_endpoint_response(status, true),
            None => EndpointAdmission::Transport,
        };
    }
    match client.get_json_with_headers_until("/library/sections", &[], deadline) {
        JsonDeadlineOutcome::Response { reply, parsed } =>
            classify_endpoint_response(reply.status, parsed.is_some()),
        JsonDeadlineOutcome::Deadline => EndpointAdmission::Timeout,
        JsonDeadlineOutcome::Transport => EndpointAdmission::Transport,
    }
}

/// A registry-less client for one origin — the Jellyfin sign-in and probe, which talk to a server
/// before it has a slot.
pub(crate) fn unregistered_client(origin: Origin, token: &str, client_id: &str) -> Client {
    Client::new(ServerId::UNSET, "", origin, token, client_id)
}

pub(crate) fn admit_source(source: &session::SourceRef, client_id: &str) -> EndpointAdmission {
    let deadline = std::time::Instant::now()
        .checked_add(std::time::Duration::from_secs(10))
        .unwrap_or_else(std::time::Instant::now);
    admit_source_until(source, client_id, deadline)
}
// #95 step 8: connection facts applied AT registration, atomically with the registry write. See
// `servers::ConnectionFacts`'s doc for why `None` means "leave unchanged" rather than "unknown".
// `register_origin` took the `ConnectionFacts` parameter directly rather than keeping a
// connection-less twin beside it — every production caller already knows a tier (or `None`) at
// registration time. `register_captured_origin_with_connection` is reached only from production
// call sites that are themselves feature-conditional today; `#[allow]` keeps a
// `--no-default-features` `cargo check` (which builds no test code) from flagging it as dead while
// it still has a real, if narrower, production caller.
#[allow(unused_imports)]
pub(crate) use servers::{
    register_captured_origin_with_connection, register_origin, ConnectionFacts,
};
// The projected play-queue row + the identity rule that locates one: op-file items rather than
// wire DTOs, so they are re-exported by name (route.rs names the row in `Plan`/`QueueInfo` — the
// rest of `timeline` is reached through `Client`'s methods and needs none).
#[allow(unused_imports)]
pub use timeline::{queue_index_of, QueueRow};
// DP_AUDIO_CODECS is defined in `devcaps`, which intersects it with the device's own codec
// table, and re-exported here — normal routing and its profile read the same codec and channel
// limits.
// `DP_SUBTITLE_CODECS` / `is_dp_subtitle` are the subtitle twin: the formats the client renders.
// `is_dp_audio_track` checks normal codec/channel eligibility, while `link_policy` constrains
// the connection. The negotiation types are Jellyfin's PlaybackInfo outcome (`jf::playback`).
#[allow(unused_imports)]
pub use transcoder::{
    DP_AUDIO_CODECS, DP_SUBTITLE_CODECS, Lane, LanguagePrefs, LinkPolicy, Negotiated, Negotiation, NoAnswer, PlayMethod, PlaybackAsk,
    Refusal, SubtitleDelivery, is_dp_audio, is_dp_audio_track, is_dp_subtitle, link_policy,
};
