# Simple iMessage Replica — Technical Specification

**Version:** 1.2
**Status:** Draft
**Scope:** A minimal push-based messaging system consisting of a Rust delivery server and an iOS client. Messages are sent from the server to recipient devices over Apple Push Notification service (APNs). The client receives messages, persists them to a local SQLite database, lets the user read their full conversation history with no network connection, and plays a user-defined (optionally custom) notification sound on arrival — as loud as the platform permits.

---

## 1. Goals and non-goals

### 1.1 Goals

The system delivers text messages from a sender to one or more recipient iOS devices using APNs as the transport, mirroring the delivery architecture of iMessage while deliberately omitting its cryptographic machinery. A Rust server owns identity, device registration, message persistence for catch-up, and the actual push send. The iOS client owns receipt, local durable storage, and offline reading. The design must correctly handle the three device-state situations that break naive push-messaging implementations: re-registration (device token rotation), After First Unlock (AFU), and Before First Unlock (BFU). A returning user must be able to open the app with the network disabled and read every message that was already delivered to the device, and the system must guarantee eventual delivery and correct ordering of messages that arrived while the app was terminated or the device was locked.

### 1.2 Non-goals

This specification explicitly excludes end-to-end encryption. Messages travel in plaintext inside a TLS channel between client and server, and the server can read message contents. There is no per-device key directory, no message signing, and no post-quantum anything — those belong to a future revision and are called out where they would attach. The spec also excludes federation (a single logical server operates the whole system), voice/video, reactions and edits, read receipts beyond a simple delivered/read flag, and Android or web clients. Group membership management is limited to a static recipient list per conversation; there is no invite/join protocol.

### 1.3 Design principles

Delivery is treated as best-effort at the APNs layer and made reliable at the application layer. APNs is a hint that new data exists, never the sole carrier of truth — every message that can be pushed is also durably stored server-side and re-fetchable, so a dropped, throttled, or coalesced push degrades to a slightly delayed sync rather than a lost message. The client's local SQLite database is the source of truth for the reading experience; the network is only ever used to *fill* it.

---

## 2. Terminology

**APNs** — Apple Push Notification service, the only sanctioned path for a server to wake or notify an iOS app.

**Device token** — an opaque, per-app, per-device value issued by APNs that the server uses to address pushes to one installation of the app. It is not stable: it rotates on reinstall, on restore-from-backup to a new device, occasionally on OS update, and can be invalidated by APNs at any time.

**Registration** — the client-initiated process of telling the server "this user is reachable at this device token." **Re-registration** is the same call repeated because the token (or the user↔device binding) changed.

**BFU — Before First Unlock.** The state of an iOS device from boot until the user first enters their passcode. In this state the data-protection keys for most classes are not yet in memory, so files and keychain items protected at higher classes are cryptographically unavailable *even to the app itself*.

**AFU — After First Unlock.** The state after the first successful unlock following boot, persisting until reboot even while the screen is subsequently locked. In AFU, data protected with the `AfterFirstUnlock` class becomes readable again; only `WhenUnlocked`-class data requires the screen to be actively unlocked.

**NSE — Notification Service Extension.** A short-lived app extension that iOS launches to process an incoming push *before* it is shown, allowing the client to write the message into local storage at receipt time rather than waiting for the user to open the app.

---

## 3. System architecture

The system has four participants: the iOS client (app + Notification Service Extension sharing an App Group container), the Rust server, APNs, and Apple's provider-authentication trust anchor (the APNs auth key). The client speaks a small HTTPS/JSON REST API to the Rust server for registration, sending, and catch-up sync. The Rust server speaks HTTP/2 to APNs to deliver pushes. APNs speaks to the client over the device's single persistent push connection. The client never talks to APNs directly for receiving, and the server never talks to the client directly for delivery — APNs is the one-way delivery bridge, and the REST API is the two-way control/catch-up bridge.

```
                        ┌─────────────────────────────────────────┐
                        │              Rust Server                 │
   ┌───────────┐  REST  │  ┌────────┐  ┌─────────┐  ┌───────────┐  │
   │ iOS client │◀──────▶│  │ HTTP   │  │ Message │  │  APNs     │  │
   │  (sender)  │  send  │  │ API    │─▶│ store   │─▶│  sender   │  │
   └───────────┘        │  └────────┘  └─────────┘  └─────┬─────┘  │
                        └───────────────────────────────────┼──────┘
                                                            │ HTTP/2 push
                                                            ▼
                                                      ┌──────────┐
                                                      │   APNs   │
                                                      └────┬─────┘
                                                           │ persistent conn
                              ┌────────────────────────────▼───────────────┐
                              │            iOS client (recipient)           │
                              │  ┌─────┐   ┌───────────────┐   ┌─────────┐  │
                              │  │ NSE │──▶│ App Group      │◀──│  Main   │  │
                              │  │     │   │ SQLite (WAL)   │   │  app UI │  │
                              │  └─────┘   └───────────────┘   └─────────┘  │
                              │      ▲  catch-up REST sync ────────┘        │
                              └──────┼──────────────────────────────────────┘
                                     └─ REST to Rust server (fill gaps)
```

The critical structural decision is that the **Notification Service Extension and the main app share one SQLite database in an App Group container.** This is what allows a message to be written to disk the moment its push arrives, independent of whether the user ever taps the notification, and is also the component most affected by BFU/AFU (Section 9).

### 3.1 Server components (Rust)

The Rust server is a single deployable binary exposing an async HTTP API (e.g. `axum`/`tokio`) backed by a relational store (PostgreSQL recommended; SQLite acceptable for a single-node deploy). Internally it is organized as: an **API layer** (registration, send, sync, receipts); a **message store** (durable persistence of every message with a monotonic per-recipient sequence number); a **device registry** (users → devices → current APNs token + state); and an **APNs sender** (an HTTP/2 client, e.g. `h2`/`reqwest` with a connection pool, holding the provider auth key and translating stored messages into APNs requests). A background **retry/reaper worker** handles APNs feedback (410 Unregistered), retries transient failures, and prunes dead tokens.

### 3.2 Client components (iOS/Swift)

The client is a Swift app plus a Notification Service Extension, both members of the same App Group so they can open the same SQLite file. Shared modules: a **storage layer** (SQLite via GRDB or SQLite.framework, WAL mode) that both targets link; a **sync engine** (in the main app) that reconciles local state against the server's message store on launch and foreground; a **push handler** (in the NSE) that parses the incoming payload and inserts the message; and a **keychain-backed credential store** holding the user's auth token and device identifiers.

---

## 4. Data model

### 4.1 Server-side schema

The server is the authority for identity, device tokens, and the durable message log. The essential tables:

| Table | Key columns | Purpose |
|-------|-------------|---------|
| `users` | `user_id` (uuid), `handle` (unique, e.g. phone/email-like identifier), `created_at` | One row per person. |
| `devices` | `device_id` (uuid), `user_id` (fk), `apns_token` (nullable), `token_state` (`active`/`stale`/`revoked`), `env` (`sandbox`/`production`), `last_registered_at`, `last_seen_seq` | One row per app installation. `apns_token` rotates; `last_seen_seq` records the highest message sequence the device has acknowledged. |
| `conversations` | `conversation_id` (uuid), `created_at` | A chat (1:1 or group). |
| `conversation_members` | `conversation_id` (fk), `user_id` (fk) | Static membership. |
| `messages` | `message_id` (uuid, client-generated), `conversation_id` (fk), `sender_user_id` (fk), `body` (text), `sent_at` (client clock), `received_at` (server clock) | The canonical message. `message_id` is client-generated for idempotency/dedup. |
| `deliveries` | `message_id` (fk), `recipient_device_id` (fk), `seq` (bigint), `apns_status`, `delivered_at`, `read_at` | Fan-out row per recipient device. `seq` is a **per-device monotonic counter** — the backbone of gap-free catch-up. |

The single most important invariant: **every message destined for a device gets a `deliveries` row with a strictly increasing per-device `seq` assigned at persist time, before any push is attempted.** The push is derived from the delivery row, not the other way around. If the push never lands, the delivery row still exists and the client will pull it during catch-up sync.

### 4.2 Client-side SQLite schema

The client mirrors a subset, optimized for offline reading and for detecting gaps. It is stored in the App Group container in WAL mode (so the NSE can write while the main app reads).

| Table | Key columns | Purpose |
|-------|-------------|---------|
| `conversations` | `conversation_id`, `title`, `last_message_preview`, `last_activity_at`, `unread_count` | Denormalized for a fast conversation list with no joins. |
| `messages` | `message_id` (pk), `conversation_id`, `sender_handle`, `body`, `sent_at`, `received_at`, `seq`, `state` (`delivered`/`read`), `source` (`push`/`sync`) | The local message log. `message_id` primary key gives free dedup between the push copy and the sync copy. |
| `sync_state` | `device_seq_high` (highest contiguous `seq` stored), `last_full_sync_at` | Lets the sync engine ask the server only for `seq > device_seq_high`. |
| `outbox` | `message_id`, `conversation_id`, `body`, `created_at`, `send_state` (`pending`/`sent`/`failed`) | Messages composed locally awaiting server ack (supports offline compose). |

Because `message_id` is a primary key and is generated once by the originating client, the same message arriving twice — once via the NSE push and again via a catch-up sync — collides on insert and is deduplicated with an upsert. This is what makes the two independent delivery paths safe to run simultaneously.

### 4.3 Sequence numbers and gap detection

Ordering and completeness both rest on the per-device `seq`. When the client stores a message it records the `seq`. On sync it computes the highest *contiguous* sequence it holds (`device_seq_high`) and requests everything above it. A message pushed out of order (say `seq` 7 arrives before 5 and 6, which is normal — APNs makes no ordering guarantee) is stored immediately but leaves a hole; the next sync pulls 5 and 6 and closes it. The UI orders by `(sent_at, seq)` so display order is stable even before holes are filled.

---

## 5. Registration and device-token lifecycle

Registration binds a user identity to a live APNs device token so the server knows where to push. It is the part of the system most prone to silent breakage, because the device token is *not* durable and the failure mode of a stale token is invisible: APNs accepts the push and drops it.

### 5.1 Initial registration

On first launch after the user authenticates (auth mechanism is out of scope; assume the client obtains a bearer token for the user), the client requests push authorization, and iOS returns a device token via `didRegisterForRemoteNotificationsWithDeviceToken`. The client then calls `POST /v1/devices/register` with the user's bearer token, the APNs token (hex), the APNs environment (`sandbox`/`production`), and a locally generated stable `device_id` (a UUID persisted in the keychain — see 5.4). The server upserts the `devices` row, sets `token_state = active`, and returns the device's current `last_seen_seq` so the client can immediately trigger a catch-up sync for anything it missed before it was registered.

### 5.2 Re-registration (token rotation)

iOS may hand the app a *new* device token at any launch, and the app must treat every `didRegisterForRemoteNotificationsWithDeviceToken` callback as authoritative. The client compares the freshly delivered token against the last one it registered (cached in the keychain) and, if different, re-registers. The server matches on the stable `device_id` (not the token) and updates `apns_token` in place, preserving the device's `seq` history and `last_seen_seq`. This is why `device_id` must be stable and token-independent: it is the join key that survives token rotation.

Re-registration is triggered by: app reinstall, restore-from-backup onto a new device, some OS updates, APNs key/topic changes, and APNs proactively invalidating a token. The client should also re-register opportunistically on every cold launch (idempotent) so a token that rotated while the app was closed is corrected promptly.

### 5.3 Token invalidation from the server side

When the APNs sender receives a `410 Unregistered` (with a `timestamp`) for a token, the server marks that `devices` row `token_state = stale` and stops pushing to it, but **retains the delivery rows**. The device is not gone — it simply has no working token right now. When that installation next launches and re-registers with a fresh token, delivery resumes and the client's catch-up sync drains everything queued while the token was dead. A device only becomes `revoked` (delivery rows prunable) on explicit sign-out or account deletion.

### 5.4 Stable device identity and the keychain

The `device_id` UUID and the cached "last registered APNs token" live in the keychain with accessibility `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`. `AfterFirstUnlock` (not `WhenUnlocked`) is required so that the NSE can read credentials it needs while the screen is locked in AFU; `ThisDeviceOnly` prevents the identity from migrating via iCloud Keychain and colliding with a restore on another device. On restore-from-backup the keychain item may or may not come across depending on backup type; the client must tolerate a missing `device_id` by generating a new one, which the server treats as a brand-new device for that user (a new fan-out target with its own `seq` stream) — correct behavior, since it genuinely is a new installation.

---

## 6. Message send flow

A send travels client → server (REST) → APNs (HTTP/2) → recipient device (persistent connection) → local SQLite. The server-side persistence happens *before* the push, so the message is durable the instant the server accepts it.

1. **Compose (sender client).** The client generates `message_id` (UUID), writes the message to its local `outbox` with `send_state = pending`, and optimistically renders it. This makes compose work offline.
2. **Submit.** `POST /v1/messages` with `{message_id, conversation_id, body, sent_at}` and the bearer token. `message_id` makes the call idempotent: a retried submit (e.g. after a flaky network) collides server-side and returns the original result rather than duplicating.
3. **Persist + fan out (server).** The server writes one `messages` row and, for every recipient device in the conversation, one `deliveries` row with the next per-device `seq`. This is the durability commit point; the server acks the sender now (`202 Accepted` with the assigned `received_at`). The sender marks its outbox row `sent`.
4. **Push (server → APNs).** For each active-token delivery, the APNs sender builds a request (Section 7) and sends it over HTTP/2. Stale-token deliveries skip the push and wait for catch-up.
5. **Receive (recipient).** APNs delivers to the device. The NSE wakes, parses the payload, and inserts into local SQLite (Section 8). If the push carried the full body, no network is needed; if it carried only a hint (large or truncated body), the NSE or the app fetches the body by `seq`.
6. **Acknowledge.** When the client has durably stored up to some `seq`, it reports `last_seen_seq` back via `POST /v1/devices/ack` (or piggybacked on the next sync). The server records it and may mark `deliveries.delivered_at`.

---

## 7. APNs integration

### 7.1 Provider authentication

The server authenticates to APNs with **token-based (JWT) provider auth** using a `.p8` signing key (ES256), the Key ID, and the Team ID. The server signs a short-lived JWT and sends it in the `authorization: bearer <jwt>` header, refreshing it well within APNs' validity window (JWTs are reusable for up to an hour; regenerate roughly every ~40 minutes and never more than once every 20). Token auth is preferred over certificate auth because one key serves all topics/environments and there is no per-app-cert expiry to manage. The key is loaded from a secret store at boot and never logged.

### 7.2 Endpoints and environment

Production pushes go to `https://api.push.apple.com:443`; development builds go to `https://api.sandbox.push.apple.com:443`. The environment a token belongs to is fixed at registration time and stored on the `devices` row; the server must send each token to the matching host or APNs returns `400 BadDeviceToken`. Connections are long-lived HTTP/2 with many multiplexed request streams; the sender maintains a pool and reuses connections.

### 7.3 Request headers

Each push is an HTTP/2 `POST` to `/3/device/<token>` with:

| Header | Value | Notes |
|--------|-------|-------|
| `:path` | `/3/device/<hex-token>` | Target device. |
| `authorization` | `bearer <jwt>` | Provider token (7.1). |
| `apns-topic` | app bundle id | For alert pushes, the bare bundle id. |
| `apns-push-type` | `alert` or `background` | **Must** match the payload; mismatches are rejected and, for `background`, silently dropped. |
| `apns-priority` | `10` (alert) / `5` (background) | Background pushes must use 5; 10 for user-visible alerts. |
| `apns-collapse-id` | optional | Coalesce rapid updates in one conversation into one visible notification. |
| `apns-expiration` | unix ts | Store-and-forward horizon. Set to a real deadline (e.g. now + 28 days) so APNs holds the message while the device is offline rather than discarding it. |
| `apns-id` | optional uuid | Echoed back for tracing; set to `message_id` for correlation. |

### 7.4 Alert + background hybrid strategy

The system uses two push types deliberately, because neither alone covers all device states:

An **alert push** (`apns-push-type: alert`, priority 10) carries the user-visible notification *and* a data payload with the message. It is delivered even in BFU and even when the app is terminated, and it launches the NSE so the client can store the message at receipt. This is the primary carrier.

A **background push** (`apns-push-type: background`, priority 5, `content-available: 1`) is used for silent catch-up nudges — for example after the server notices a device drained its stale-token backlog, or to prompt a pre-fetch. Background pushes are throttled by iOS, are **not** delivered in BFU, and may be delayed or coalesced, so they are strictly an optimization; correctness never depends on one arriving.

The rule of thumb encoded in the server: anything the user must eventually see is sent as an `alert` with a long `apns-expiration`; background pushes only ever *accelerate* a sync that catch-up would perform anyway.

### 7.5 Payload format

An alert push payload carries both the display fields and enough data to store the message without a round-trip when it fits:

```json
{
  "aps": {
    "alert": { "title": "Alice", "body": "See you at 6" },
    "sound": "alice_tone.caf",
    "badge": 3,
    "mutable-content": 1,
    "thread-id": "<conversation_id>"
  },
  "m": {
    "message_id": "<uuid>",
    "conversation_id": "<uuid>",
    "sender_handle": "alice",
    "sent_at": 1737700000,
    "seq": 42,
    "sound_name": "alice_tone.caf",
    "body": "See you at 6"
  }
}
```

`mutable-content: 1` is what causes iOS to launch the NSE before display. The custom `m` object is the app's own data. The `aps.sound` field names the notification sound (Section 8.4); for a loudness-forcing critical alert it becomes an object instead of a string: `"sound": {"critical": 1, "name": "alice_tone.caf", "volume": 1.0}`. The mirrored `m.sound_name` lets the NSE re-resolve the sound to a per-sender custom file it may have downloaded. The total payload must stay within the APNs 4 KB limit (4096 bytes); if `body` would push it over, the server omits `body` from `m` and sets a `truncated: true` flag, and the NSE fetches the full body by `seq` before finishing (falling back to a plain notification if the fetch times out — see 8.2). `thread-id` groups notifications by conversation in the OS notification UI.

---

## 8. Client receive and storage

### 8.1 Storing at receipt via the Notification Service Extension

When an alert push with `mutable-content: 1` arrives, iOS launches the NSE and calls `didReceive(_:withContentHandler:)`. The NSE opens the shared App Group SQLite database, reads the `m` payload, and performs an upsert into the local `messages` table keyed by `message_id` (dedup against any copy a prior sync already stored), updating the denormalized `conversations` row (`last_message_preview`, `last_activity_at`, `unread_count`). It then calls the content handler with the (possibly enriched) notification content for display. The user has now *not* opened the app, yet the message is durably on disk — so a later offline launch shows it.

The NSE runs under tight constraints: a few seconds of wall-clock time and limited memory, and it may be skipped entirely under memory pressure. Storage work must therefore be minimal and transactional — a single upsert, no heavy processing — and the NSE must be idempotent because iOS can invoke it more than once for retried pushes. All durable-write logic lives in a shared framework linked by both the NSE and the app so the two paths write identically.

### 8.2 Handling truncated payloads

If the payload has `truncated: true`, the NSE attempts a short REST fetch (`GET /v1/messages/<message_id>`) to get the full body within its time budget. On success it stores the complete message. On timeout or failure it stores what it has (a placeholder body plus the `seq`) and lets the next foreground sync replace it; the `message_id` upsert makes that replacement seamless. The notification still displays, degraded to the title only if necessary.

### 8.3 Foreground sync and offline reading

When the app enters the foreground it runs the sync engine: read `device_seq_high` from `sync_state`, call `GET /v1/sync?since=<device_seq_high>`, upsert every returned message, advance `device_seq_high` to the new highest contiguous `seq`, and post `last_seen_seq` back. This closes any gaps left by dropped, throttled, or truncated pushes and by stale-token windows.

Offline reading requires no network at all: the conversation list and message history render entirely from local SQLite. The denormalized `conversations` table means the list view needs no joins, and messages load by `conversation_id` ordered by `(sent_at, seq)`. The sync engine only runs when connectivity exists; its absence never blocks reading. This is the payoff of storing at receipt time in the NSE — the database is already warm before the user opens the app, whether or not they are online now.

### 8.4 Custom notification sound and loudness

The requirement is that an arriving message plays a user-defined, possibly custom, ringtone as loudly as possible. On iOS this splits into two independent problems: *which sound plays* (fully solvable) and *how loud it plays and whether it can override silencing* (solvable only with a special Apple entitlement). The spec treats them separately so the achievable part ships regardless of whether the entitlement is granted.

**Selecting the sound.** A notification's sound is chosen by the `aps.sound` field of the push and/or overridden by the NSE setting `content.sound` before display. Both the server and the NSE can therefore pick a per-conversation or per-sender tone. The resolution order is: the NSE reads `m.sound_name` (and its own local per-sender preference), and if the referenced file is present and readable it sets `content.sound = UNNotificationSound(named:)`; otherwise it leaves the server-provided `aps.sound`; otherwise the system default. The server stores each user's chosen tone-per-conversation and stamps `aps.sound`/`m.sound_name` at send time so the correct tone plays even when the NSE is skipped (Section 9).

**What "custom" can and cannot mean.** iOS does **not** grant apps access to the system Tones/ringtone library, so "custom ringtone" means a sound file the user imports or downloads *into this app*, not a tone from their iOS ringtone picker. Custom sound files must satisfy Apple's constraints or they silently fall back to the default: encoded as Linear PCM, MA4 (IMA/ADPCM), µLaw, or aLaw; packaged as `.caf`, `.aif`, or `.wav`; **30 seconds or shorter** (longer sounds are replaced by the default); and located in the app's main bundle or in the `Library/Sounds` directory of the app (or App Group) container. User-supplied audio (e.g. an `.mp3` the user picks) must be transcoded to one of these formats and written into `Library/Sounds` before it can be referenced by name. A small **tone manager** module owns this: import → validate/transcode → store in `Library/Sounds` → expose by filename.

**Loudness — the entitlement boundary.** A normal notification sound plays at the user's current ringer/notification volume and **respects the silent switch and Focus/Do Not Disturb**; an app cannot raise the volume or override those. The only sanctioned mechanism to force volume and bypass the silent switch and Focus is **Critical Alerts**, which requires the `com.apple.developer.usernotifications.critical-alerts` entitlement — a special capability that must be requested from Apple with written justification and is normally granted only to health, safety, security, and public-safety apps. With it, the app requests the `.criticalAlert` authorization option and sends a critical sound: server payload `"sound": {"critical": 1, "name": "alice_tone.caf", "volume": 1.0}`, or client-side `UNNotificationSound.criticalSoundNamed("alice_tone.caf", withAudioVolume: 1.0)`, where `volume` is `0.0–1.0` and `1.0` is as loud as iOS will play. This is the *only* path to "as loud as possible."

**Two-tier design.** Because a generic messaging app is unlikely to be approved for Critical Alerts, the spec defines two tiers and a capability flag (`critical_sound_enabled`) resolved at runtime from the granted entitlement:

| Tier | Requires | Behavior on arrival |
|------|----------|---------------------|
| Standard (default) | Nothing beyond push permission | Plays the user's chosen custom tone at the user's ringer/notification volume; obeys the silent switch and Focus. This is the shipping baseline. |
| Critical (if entitled) | `com.apple.developer.usernotifications.critical-alerts` granted by Apple + user grants `.criticalAlert` | Plays the custom tone at a forced volume up to `1.0`, overriding the silent switch and Focus. Reserved for users who explicitly opt in, since it is deliberately intrusive. |

If the entitlement is absent, the server simply emits the string form of `aps.sound` and the client uses standard notification sound APIs — no code path breaks, the app just cannot exceed system volume. The loudness ceiling is a platform policy limit, not an implementation gap, and the spec states that plainly rather than implying a workaround exists (there is none that passes App Review — background-audio hacks to play louder sound on a silent device are rejected).

**BFU interaction.** Notification sound is part of the display path, so a message arriving in BFU (Section 9) still *plays a sound* even though the NSE cannot store the message. But a user-custom tone stored in the `AfterFirstUnlock`-protected container is unreadable in BFU, so in that window the system falls back to a **default tone bundled in the app's main bundle** (the bundle is not data-protected and is always readable). To guarantee the intended tone plays even in BFU, the tone manager may keep a copy of the active tone in the main bundle / an unprotected location; otherwise BFU arrivals use the bundled default and the custom tone resumes from first unlock onward. Critical alerts behave the same way with respect to storage — they can *sound* in BFU, but message persistence still waits for first unlock.

---

## 9. BFU and AFU handling

This is the section that separates a toy from a correct implementation. The problem: iOS Data Protection can make the app's own database and credentials *unreadable to the app itself* depending on lock state, and the NSE can be launched to store a message precisely when the device is in that unreadable state. The design must choose data-protection classes that keep the receive-and-store path working after first unlock, while being explicit about what is and is not possible before first unlock.

### 9.1 The three lock states that matter

**BFU (Before First Unlock):** from boot until the first passcode entry. Keys for the `Complete`, `CompleteUnlessOpen`, and `WhenUnlocked` protection classes are not in memory. Files and keychain items in those classes cannot be read or written — by anyone, including our NSE. Only `AfterFirstUnlock`-class data is *also* still sealed here (its key isn't loaded until first unlock either). Effectively, in BFU almost nothing app-specific is accessible.

**AFU (After First Unlock):** after the first unlock, until reboot. The `AfterFirstUnlock` class key is now resident in memory and stays resident even when the user re-locks the screen. Data in that class is readable whenever the app or NSE runs, locked screen or not. `WhenUnlocked` data is readable only while the screen is actively unlocked.

**Unlocked:** screen actively unlocked. Everything, including `WhenUnlocked` data, is accessible.

### 9.2 Protection classes chosen for each store

To make the NSE's store-on-receipt path work in the common case (device booted, unlocked once, now sitting locked in a pocket when a message arrives), the durable stores are set to `AfterFirstUnlock`:

| Data | Protection class | Rationale |
|------|------------------|-----------|
| SQLite DB file + WAL/SHM (App Group container) | `NSFileProtectionCompleteUntilFirstUserAuthentication` (= `AfterFirstUnlock`) | NSE can open and write it whenever the device is in AFU, even with the screen locked. This is the default file protection class and the correct one here. |
| Keychain: `device_id`, cached APNs token, bearer token | `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` | NSE can read the bearer token to do a truncated-body fetch while locked; `ThisDeviceOnly` blocks iCloud migration. |
| Any highly-sensitive item (none in this no-encryption design) | `WhenUnlockedThisDeviceOnly` | Reserved for a future E2EE key; would restrict NSE writes to the unlocked window. |

Choosing `AfterFirstUnlock` (rather than the stricter `WhenUnlocked`) for the database is the key trade-off: it accepts that message data at rest is readable whenever the device is powered on and has been unlocked once, in exchange for the NSE being able to store incoming messages while the screen is locked. For a plaintext, no-E2EE design this is the right balance; a future encrypted revision would revisit it.

### 9.3 Behavior in each state

**Message arrives in AFU, screen locked (the common case).** APNs delivers the alert push; iOS launches the NSE; the `AfterFirstUnlock` database key is in memory; the NSE opens SQLite and stores the message. The user later unlocks and finds the message already on disk. Works fully, including the optional truncated-body fetch (bearer token is `AfterFirstUnlock`-readable).

**Message arrives in BFU (device booted, never unlocked).** APNs still *delivers* the alert push and iOS still shows the notification, because the notification display path does not require our protected data. But the NSE **cannot open the `AfterFirstUnlock`-protected database** — the key isn't loaded — so it cannot store the message at receipt. The design handles this by not depending on it: the NSE detects the write failure (or pre-checks `isProtectedDataAvailable`), skips storage, and lets the message be captured by catch-up sync once the app runs after first unlock. The server's durable `deliveries` row and long `apns-expiration` guarantee the message is still retrievable. So the *notification* appears in BFU; the *stored copy* lands at first unlock via sync. No message is ever lost — it is only stored later.

**App opened from cold in BFU is not possible** — the user must unlock to reach the home screen, so by the time the app UI runs the device is at least AFU and the database is readable. This means the offline-reading experience never has to cope with BFU: reading always happens in AFU or Unlocked.

This is exactly the behavior Signal exhibits: because Signal's message database key is only available after first unlock, Signal cannot decrypt or store an incoming message in BFU and instead shows a generic *"You may have new messages"* notification until the user unlocks, at which point its extension processes the queue. Our design is the same shape (generic/default notification in BFU, real storage at first unlock via sync) — see Section 15.

### 9.4 Detecting and reacting to protected-data availability

The NSE checks `isProtectedDataAvailable` (or catches the SQLite open error) before attempting a write. When unavailable (BFU), it enriches the notification for display if possible and returns without storing, recording nothing. The main app observes `protectedDataDidBecomeAvailable`/first-unlock and `applicationDidBecomeActive` to kick off the catch-up sync that stores whatever the NSE had to skip. The server-side backstop (durable delivery rows + generous expiration) is what makes skipping safe.

---

## 10. Delivery semantics and reliability

Delivery is **at-least-once** end to end, made to *present* as exactly-once by client-side dedup on `message_id`. The guarantees:

**No loss.** Every accepted message is persisted with per-device `deliveries` rows before any push. Pushes are best-effort; the durable log plus catch-up sync (`GET /v1/sync?since=`) is the reliable channel. A message can be delayed (device offline past `apns-expiration`, BFU, throttling) but not lost, because it remains fetchable by `seq` until the device acks it.

**Dedup.** The push copy and the sync copy of the same message share a client-generated `message_id`, which is a SQLite primary key; concurrent arrival upserts to one row.

**Ordering.** Per-device `seq` gives a total order for display and a gap detector for completeness. APNs may reorder or coalesce, so the client sorts by `(sent_at, seq)` and closes holes on sync; it never assumes push arrival order equals send order.

**Catch-up.** On every foreground and after every first-unlock, the client pulls `seq > device_seq_high`. This single mechanism covers all the "message wasn't stored by a push" cases uniformly: BFU skips, truncated-payload fallbacks, throttled background pushes, stale-token windows, and app-was-terminated gaps.

**Backpressure and coalescing.** For a burst in one conversation the server may set `apns-collapse-id` so the user sees one notification, while every individual message still gets its own delivery row and `seq` and is stored individually. Visible coalescing never collapses stored history.

---

## 11. Server HTTP API

All endpoints are HTTPS/JSON and require the user bearer token unless noted. Errors use standard status codes with a `{error, detail}` body.

| Method | Path | Body / params | Purpose |
|--------|------|---------------|---------|
| `POST` | `/v1/devices/register` | `{device_id, apns_token, env}` | Create/update the device↔token binding; returns `{last_seen_seq}`. Idempotent on `device_id`. |
| `POST` | `/v1/devices/ack` | `{device_id, last_seen_seq}` | Advance the device's acknowledged sequence. |
| `POST` | `/v1/devices/unregister` | `{device_id}` | Sign-out; marks device `revoked`, stops pushes. |
| `POST` | `/v1/messages` | `{message_id, conversation_id, body, sent_at}` | Submit a message; persists + fans out + pushes. Idempotent on `message_id`. Returns `{received_at}`. |
| `GET` | `/v1/messages/{message_id}` | — | Fetch one message's full body (used by NSE for truncated payloads). |
| `GET` | `/v1/sync` | `?device_id=&since=<seq>&limit=` | Return messages with `seq > since` for this device, ascending; the catch-up channel. |
| `POST` | `/v1/conversations` | `{member_handles[]}` | Create a conversation with a static member list. |
| `GET` | `/v1/conversations` | — | List the user's conversations (for a fresh install to bootstrap). |

### 11.1 Idempotency and auth notes

`message_id` and `device_id` are both client-generated and used as idempotency keys so retried writes never duplicate. The bearer token authenticates the *user*; the server checks that the `device_id` and conversation membership belong to that user on every call. Registration must reject a token/`env` mismatch early (a sandbox token registered against production, or vice versa) since it would otherwise fail silently at push time.

---

## 12. Failure modes and edge cases

**Stale token (silent-drop trap).** A rotated-but-not-re-registered token makes APNs accept and discard pushes. Mitigated by opportunistic re-registration on every cold launch, by acting on `410 Unregistered` to mark tokens `stale`, and by catch-up sync that doesn't depend on push at all.

**Restore to a new device.** Keychain `device_id` may not survive; the client generates a new one and the server treats it as a new device with a fresh `seq` stream. The user's message history repopulates from `GET /v1/conversations` + `/v1/sync`. No duplication because messages still upsert on `message_id`.

**Reinstall.** New token, possibly new `device_id`; same path as restore. Prior local SQLite is gone, so the client does a full sync from `seq` 0 for the (new) device.

**NSE skipped under memory pressure or BFU.** Message isn't stored at receipt; caught by the next sync. Notification may or may not have shown; correctness unaffected.

**Payload over 4 KB.** Body omitted, `truncated` flag set, NSE fetches by `message_id` or defers to sync (Section 8.2).

**Custom tone missing, wrong format, or too long.** iOS silently substitutes the default sound. The tone manager validates format/duration on import and never references an unvalidated file, so the failure surfaces at import time (where the user can fix it) rather than silently at notification time. In BFU the custom tone in the protected container is unreadable and the bundled default plays (Section 8.4).

**Critical Alerts entitlement not granted / user declines.** `critical_sound_enabled` resolves false; the client falls back to the Standard tier automatically. The custom tone still plays, but at system volume and subject to the silent switch and Focus. No feature is lost beyond forced loudness, which is a platform policy limit.

**Clock skew.** `sent_at` is a client clock and only used as the *primary* display sort with `seq` as tiebreak; server `received_at` and per-device `seq` are the authoritative monotonic values, so a wrong client clock cannot reorder relative to the authoritative stream in a way that loses messages.

**APNs outage.** Pushes fail; nothing is lost. The retry worker backs off, and once APNs recovers (or the client next foregrounds) everything drains via stored deliveries and sync.

**Duplicate submit from sender.** Idempotent on `message_id`; returns the original result.

---

## 13. Security considerations

Even without E2EE, the transport and control plane must be hardened. All client↔server traffic is TLS 1.3 with certificate validation (optionally pinned). The bearer token is stored `AfterFirstUnlockThisDeviceOnly` in the keychain, never in `UserDefaults` or the App Group plist. The APNs `.p8` signing key is a top-tier secret, loaded from a secret manager, never logged, and rotatable. Because the server can read message bodies (an explicit non-goal to prevent), the message store is the sensitive asset: encrypt at rest, minimize retention (prune delivered+acked messages past a window), and scope database credentials tightly. The known residual weaknesses versus real iMessage are stated plainly: the operator can read messages, message metadata is fully visible server-side, and there is no protection against a compromised server — all acceptable under this spec's non-goals, and all addressed by the future E2EE revision that would slot per-device keys into registration (Section 5) and encrypt the `body` before it reaches `POST /v1/messages`.

---

## 14. Future extensions

The design leaves clean seams for later work. **E2EE** attaches at registration (publish per-device public keys to a directory table alongside `apns_token`) and at send (encrypt `body` per recipient device before submit; server fans out ciphertext, `seq`/delivery machinery unchanged). **Read receipts and typing indicators** ride as additional background pushes and small delivery rows. **Multi-device per user** already falls out of the per-device fan-out model — the `deliveries` table is keyed by device, so adding a second device for a user is just another fan-out target. **Attachments** follow the iMessage pattern: upload the blob to object storage, put only a URL (and, in a future encrypted world, a key) in the message body, keeping pushes within the 4 KB limit.

---

## 15. Validation against Signal (open-source reference)

Because Signal is the closest fully open-source system to what this spec describes, its published architecture is used here as an independent double-check of the non-obvious design decisions. Where this spec and Signal agree, the decision is de-risked; where they differ, the difference is deliberate and noted.

**Local storage in a shared SQLite database — confirmed.** Signal-iOS stores its messages in a local SQLite database accessed through GRDB, encrypted at rest with SQLCipher, living in a shared App Group container so both the app and its extensions can open it. This spec's choice of GRDB-over-SQLite in an App Group container (Section 4.2) is the same pattern; the only difference is that this spec's database is not SQLCipher-encrypted, a direct consequence of the no-E2EE non-goal. If encryption is added later, adopting SQLCipher exactly as Signal does is the natural path.

**Store-at-receipt via a Notification Service Extension — confirmed.** Signal-iOS uses an NSE that processes the incoming push and writes the message into the shared database before the user opens the app, which is why Signal messages are already present offline. This spec's NSE-store-on-receipt design (Section 8.1) mirrors that role directly, including the constraint that all durable-write logic live in a shared framework linked by both the app and the extension.

**Push as a trigger, server as the source of truth — confirmed.** Signal does not treat the push as the authoritative carrier of message content; the extension reconciles with the Signal service to obtain messages. This spec makes the same choice explicit with durable per-device `deliveries` rows and a catch-up `GET /v1/sync` (Sections 4.1, 10): the push only ever accelerates a sync that would happen anyway. This is the single most important reliability decision and Signal validates it.

**AfterFirstUnlock keychain accessibility and the BFU limitation — confirmed.** Signal's inability to process messages before first unlock — surfaced to users as the generic *"You may have new messages"* notification — is the same mechanism this spec describes in Section 9: the database/credential keys are not resident in BFU, so the extension cannot store the message and defers to first-unlock sync. That a security-focused, widely-audited app accepts exactly this limitation is strong evidence the BFU handling here is correct rather than a workaround.

**Rust placement — differs, deliberately.** In Signal's stack, Rust is the language of `libsignal` (the protocol and cryptographic primitives), while the Signal server itself is Java. This spec puts the *server* in Rust, which is a reasonable, modern choice for an async push-delivery service but is not "how Signal does it." Nothing in the design depends on the server language; the Rust server here is an implementation preference, not a Signal-derived requirement.

**Loudness / Critical Alerts — differs, and Signal supports the caution.** Signal ships custom in-app notification sounds but does *not* force volume or override the silent switch by default; it does not present itself as a Critical-Alerts app. That a security/safety-adjacent app with strong justification still uses ordinary notification sound behavior reinforces Section 8.4's position: forcing "as loud as possible" is gated behind an Apple entitlement that even Signal does not lean on, so a general messaging app should treat the Standard tier as the baseline and Critical as an unlikely-to-be-granted upgrade.

*Sources for these cross-checks are listed with the response that introduced this section; the primary references are the Signal-iOS repository/DeepWiki architecture, the Signal-Pods SQLCipher component, and the libsignal (Rust) repository.*

---

## 16. Acceptance criteria

Each criterion is written to be independently testable (Given / When / Then). IDs are stable so tests and tickets can reference them. "Stored" means present and readable in the client's local SQLite; "delivered row" means a server-side `deliveries` row with an assigned per-device `seq`.

### 16.1 Registration and re-registration

**AC-REG-1 — Initial registration.** *Given* a freshly installed app and an authenticated user, *when* iOS returns a device token and the client calls `POST /v1/devices/register`, *then* the server has a `devices` row binding `user_id`↔`device_id`↔`apns_token` with `token_state = active`, and the response returns the device's current `last_seen_seq`.

**AC-REG-2 — Token rotation re-registers in place.** *Given* a registered device whose APNs token changes on a later launch, *when* the client detects the new token differs from the keychain-cached one and re-registers, *then* the server updates `apns_token` on the *same* `device_id` row without creating a new device and without resetting `seq`/`last_seen_seq`.

**AC-REG-3 — Opportunistic cold-launch re-registration is idempotent.** *Given* a registered device, *when* the app cold-launches and re-registers with an unchanged token, *then* server state is unchanged (no duplicate device, no `seq` disruption) and the call succeeds.

**AC-REG-4 — Stale token is retired, not lost.** *Given* the APNs sender receives `410 Unregistered` for a token, *when* the reaper processes it, *then* the device is marked `token_state = stale`, no further pushes are attempted to it, and its `deliveries` rows are retained.

**AC-REG-5 — Recovery after stale.** *Given* a `stale` device, *when* that installation next launches and re-registers with a fresh token, *then* `token_state` returns to `active` and a subsequent sync returns every message queued during the stale window with no gaps.

**AC-REG-6 — Reinstall / restore to new device.** *Given* an installation whose keychain `device_id` is absent (reinstall or restore), *when* the client generates a new `device_id` and registers, *then* the server treats it as a new device with its own `seq` stream, and a full sync from `seq` 0 repopulates history with no duplicate rows (dedup on `message_id`).

### 16.2 Delivery, ordering, and reliability

**AC-DEL-1 — Persist-before-push.** *Given* an accepted `POST /v1/messages`, *when* the server responds `202`, *then* a `messages` row and one `deliveries` row per recipient device (each with a unique increasing `seq`) exist *before* any APNs request is issued.

**AC-DEL-2 — No loss on push failure.** *Given* a recipient device that is offline or has a stale token when a message is sent, *when* the device later syncs, *then* the message is returned and stored, even though no push was ever delivered.

**AC-DEL-3 — Exactly-once presentation.** *Given* the same message arrives both via NSE push and via a later sync, *when* both are processed, *then* exactly one row exists locally (upsert on `message_id` primary key).

**AC-DEL-4 — Ordering and gap closure.** *Given* pushes arrive out of order (e.g. `seq` 7 before 5 and 6), *when* the next sync runs, *then* the missing `seq` 5 and 6 are fetched and stored, `device_seq_high` advances only over the contiguous range, and the UI shows messages ordered by `(sent_at, seq)`.

**AC-DEL-5 — Idempotent send.** *Given* the sender retries `POST /v1/messages` with the same `message_id`, *when* the server processes the retry, *then* no second message/delivery is created and the original `received_at` is returned.

**AC-DEL-6 — Acknowledgement advances state.** *Given* a client has stored contiguously up to some `seq`, *when* it posts `last_seen_seq`, *then* the server records it and does not re-serve those messages on the next sync.

### 16.3 AFU / BFU behavior

**AC-AFU-1 — Store while locked after first unlock.** *Given* the device is in AFU with the screen locked, *when* an alert push arrives, *then* the NSE opens the shared SQLite database and stores the message before display, and the message is readable on next app open.

**AC-BFU-1 — Notification shown, storage deferred in BFU.** *Given* the device is in BFU (booted, never unlocked), *when* an alert push arrives, *then* a notification is displayed, the NSE does *not* fail hard (it detects `isProtectedDataAvailable == false` and skips storage), and no partial/corrupt row is written.

**AC-BFU-2 — First-unlock catch-up.** *Given* one or more messages arrived during BFU, *when* the user first unlocks and the app/sync runs, *then* all such messages are fetched via sync and stored, with no loss and no duplication.

**AC-OFF-1 — Fully offline reading.** *Given* previously stored messages and no network connectivity, *when* the user opens the app, *then* the conversation list and full message history render entirely from local SQLite with no network calls required.

### 16.4 Custom notification sound and loudness

**AC-SND-1 — Per-conversation custom tone plays.** *Given* a user has assigned a valid custom tone to a conversation, *when* a message in that conversation arrives (device not silenced), *then* the notification plays that tone rather than the default.

**AC-SND-2 — Format/duration validation at import.** *Given* a user imports an audio file that is not a supported format or exceeds 30 seconds, *when* the tone manager processes it, *then* it is transcoded to a supported CAF/AIF/WAV ≤30 s or rejected with a clear error — and the app never references an unvalidated file that iOS would silently replace.

**AC-SND-3 — BFU tone fallback.** *Given* a custom tone stored in the protected container and a message arriving in BFU, *when* the notification is presented, *then* it plays the default tone bundled in the app's main bundle (readable in BFU), and the custom tone resumes for arrivals after first unlock.

**AC-SND-4 — Standard tier respects system settings.** *Given* the Critical Alerts entitlement is not granted, *when* a message arrives while the device is on silent or in a Focus mode, *then* the app does not sound louder than, or override, the user's system settings (no background-audio workaround is attempted).

**AC-SND-5 — Critical tier forces loudness only when entitled and opted in.** *Given* the `com.apple.developer.usernotifications.critical-alerts` entitlement is granted *and* the user has granted `.criticalAlert`, *when* a message arrives on a silenced device, *then* the notification plays the tone at the configured volume (up to 1.0), overriding the silent switch and Focus; *and given* either the entitlement or the user grant is absent, *then* the client automatically falls back to the Standard tier with no error.

### 16.5 Security and data handling

**AC-SEC-1 — Transport security.** *Given* any client↔server call, *when* it is made, *then* it uses TLS (1.3) with certificate validation, and no message content or credential is transmitted in cleartext.

**AC-SEC-2 — Credential storage class.** *Given* the bearer token, `device_id`, and cached APNs token, *when* stored, *then* they reside in the keychain with `AfterFirstUnlockThisDeviceOnly` accessibility (readable by the NSE in AFU, not migrated via iCloud), and never in `UserDefaults` or a plist.

**AC-SEC-3 — Provider key handling.** *Given* the APNs `.p8` signing key, *when* the server runs, *then* the key is loaded from a secret store, never written to logs, and the signed JWT is refreshed within APNs' validity window (regenerated well under one hour and not more often than the documented minimum).

**AC-SEC-4 — Environment matching.** *Given* a device token registered for `sandbox` or `production`, *when* the server pushes, *then* it targets the matching APNs host, and a token/environment mismatch is rejected at registration rather than failing silently at push time.


