# Shared Chrome design model

`SharedChrome.tla` is a finite abstract design model of the owned-tab broker at `fc3f706`. It does not prove the Rust implementation. The later observation-first recovery policy is outside this model: successful fresh observation can admit a different action, while the latest identical unconfirmed action remains blocked. The model's terminal `uncertainExecute` phase must not be presented as proof of that newer recovery policy. Its recorded counts apply only to these unchanged model inputs. Run the checker from the repository root:

```sh
npx --yes everystate@0.4.6 -json -workers 2 spec/SharedChrome.tla
```

## Bounds and identities

The configuration uses three stable handles, two owners, capacity for two tabs, and two workers. Each handle has one browser WebSocket identity and one explicitly attached flattened CDP session identity. Both identities use the handle's model value in separate fields. They are distinct namespaces, not a claim that CDP assigns identical strings.

Each connection sends at most three requests: create, execute, and close. These names are finite request IDs, unique within that connection. Different connections may use the same request ID. No connection reconnects and no handle is reused. This checks one bounded operation cycle, not arbitrary-length command sequences.

## Modeled transitions

1. `Reserve` assigns an owner and occupies capacity before handshake or `Launch` can send create. `CancelBeforeLaunch` releases a reserved slot only with no writer, connection, session, sent requests, queued work or possible live browser. It works before or after shutdown, records no effect, and retires rather than reuses the handle. After any attempted create send, pending, failed and uncertain tabs retain capacity until confirmed closure.
2. `Queue` checks owner and handle before scheduling an effect. Each tab has one queue slot and one writer slot. The worker bound applies across tabs; separate tabs can run at once. A close queued during execution cannot start until that execution settles.
3. `Complete` consumes a reply only when connection, session and request ID match the current writer. Creation and `Target.closeTarget` use the root browser connection with no session ID (`None`); only execution uses the attached flattened session. Mismatched replies, stale completions, foreign-owner requests and unknown handles have explicit no-effect predicates. Detach events use the connection/session fence.
4. `LoseResponse` settles the local worker into a quarantined uncertain state. It never resends create, execute or close. `Detach` fails that handle closed without changing other handles. `ConfirmClosed` is an explicit observation of closure of that exact browser, not a retry.
5. `Shutdown` stops admission and clears queued work. Started writers may settle before `ChoosePolicy` selects keep or close-owned. Close-owned sends close only on an attached owned connection. Failed or uncertain browsers remain quarantined until closure is confirmed.

The rejection predicates cover quantified owners/handles, connection/session/request envelopes, and event envelopes. Every rejected input leaves all variables unchanged. Because the unknown handle `None` always enables rejection, their union is exactly one stuttering transition. `Next` uses that single transition instead of generating duplicate identical successors. Valid completions and events still quantify all finite identity combinations and must pass their identity guards.

## Checked safety contracts

| Invariant | Contract |
| --- | --- |
| `TypeOK` | State stays within the finite domains. |
| `Capacity` | Reservations, pending creation and uncertainty count toward max-tabs. |
| `WorkerBound`, `OwnedWriters` | The worker pool is bounded; each tab has one owner and at most one writer on its own connection/session. |
| `NoForeignEffects` | Every recorded browser effect names the assigned owner and owned connection. |
| `NoCrossSessionConsumption` | Every consumed response matches its expected connection, session and request identity. |
| `NoRequestReuse` | No request ID is sent twice on a connection, including after uncertainty. |
| `StableHandles` | Closed/failed handles have no writer; handle identities cannot retarget another browser. Closed browsers are not live. |
| `ShutdownFence` | No queued work survives shutdown admission closure. |

## Checker result

Everystate 0.4.6 completed exhaustive reachable-state exploration of the cancellation-refined model with exit status 0. All nine configured invariants passed. The queue was empty at completion; this was not simulation or a depth cutoff.

Exact command:

```sh
npx --yes everystate@0.4.6 -json -workers 2 spec/SharedChrome.tla
```

Exact output:

```json
{"status":"ok","generated":8335792,"distinct":1501584,"queue":0,"depth":32}
```

The CLI was checked first with `npx --yes everystate@0.4.6 --help`. No Java, paid model API, browser, or application test suite was used. The checker was run with a 120,000 ms process timeout and finished within that bound.

## Assumptions and limits

The private IPC socket's OS user ownership is an implementation premise. Owner strings prevent accidental cross-client access; they do not authenticate a malicious process running as the same OS user.

`Launch` and `Shutdown` assume a shared admission mutex. The launch permit covers the running-state check through settlement of the initial `Target.createTarget` send, not the response wait. Stop cannot acknowledge while an already-admitted send is unsettled. A handshake completing after stop is rejected as `SERVER_STOPPING` with zero create sends and can use `CancelBeforeLaunch`. Handshake itself is abstracted away: the model's `connection = None` in a reserved slot means no admitted create transport identity, not proof that no physical handshake occurred. If a send was attempted, even a send failure is uncertain and cannot use cancellation. This synchronization is an implementation premise, not a proof of mutex code.

`Complete` models a matched command outcome, including any navigation completion contract. An unsolicited frame event alone cannot complete navigation; DOM loading and navigation-event aggregation are outside the model. `Event` only models identity-fenced detach.

The one-writer field models a correctly held tab mutex. Immutable owner/connection assignments and the attached-session mapping are design rules, not extracted facts about Rust. Browser effects are recorded at send time. A lost reply may leave an unobserved remote effect, so uncertainty retains capacity. The model does not claim exactly-once remote execution, eventual response delivery, eventual closure, or shutdown completion when the browser cannot be reached.

`ConfirmClosed` requires reliable evidence about the exact owned browser. It cannot mean a timeout, missing target, or an unverified cleanup attempt. The model assumes no process restart, no persistent-registry recovery, and no external reassignment of browser identities. The implementation's random per-run handle epoch is outside this model; this check does not verify rejection of stale handles across restart. Keep-owned can intentionally leave live browsers. Stuttering input rejection means this is a safety check, not a deadlock or liveness proof.

Inspect the checker result and these assumptions before using the model to review an implementation.

# Managed browser design model

`ManagedBrowser.tla` is a finite abstract model of how `browser serve --profile-dir` shares one profile between servers. It does not prove the Rust implementation.

```sh
npx --yes everystate@0.4.6 -json -workers 2 spec/ManagedBrowser.tla
```

Two servers contend for one profile. Two browsers exist: `own` runs on the profile, and `foreign` is any other browser that answers on the endpoint the profile recorded. Either browser can exit at any step and leave its record behind. Every initial combination of record, liveness and exit policy is explored.

| Invariant | Contract |
| --- | --- |
| `OneBrokerPerProfile`, `LockHeldUntilSettled` | At most one server holds the profile, from before it looks for a browser until its exit policy has settled. |
| `NoForeignAdoption` | A server never serves tabs from a browser running on another profile. |
| `NoForeignClose` | No close request reaches such a browser. |
| `OneLaunchPerServe` | A server starts the browser at most once. |

Result: `{"status":"ok","generated":3215,"distinct":1094,"queue":0,"depth":15}`, exit status 0, queue empty.

The model was also run with `Attach` changed to adopt whatever answers on the recorded endpoint. That variant fails `NoForeignAdoption` at depth 3, so the invariant can fail.

Limits: `NoForeignClose` and `OneLaunchPerServe` follow from the guards as written, so they document the rule more than they test it. `Start` and `Release` are single steps. The model leaves out a start that fails or times out, a probe that times out, and a quit that is not confirmed within 30 seconds: in that last case the server reports `BROWSER_QUIT_UNCONFIRMED` and drops the lock while the browser may still be closing.

Premises: `flock` is exclusive and released when the server exits; a browser reports its true command line over CDP; `Release` abstracts the wait for the browser process to exit as one step.
