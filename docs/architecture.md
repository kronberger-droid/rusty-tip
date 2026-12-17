# How rusty-tip is put together

A map for reading the code: which layer does what, how a command and a measured value travel between your routine and the instrument, and where the log comes from.
For using the pieces, see the [library guide](library.md).

## The layers

Every program in the toolbox sits on the same stack.
Each layer only talks to the one below it, and the hardware is behind one trait, so everything above it runs unchanged against the in-memory mock.

```mermaid
flowchart TB
    subgraph bins ["binaries (bin/)"]
        direction LR
        gui["rusty-tip-gui<br/>workbench"]
        cli["rusty-tip<br/>JSON CLI"]
        cd["const-distance<br/>baseline"]
        tp["tip-prep"]
    end

    session["Session + Job<br/>one connection, many runs<br/>src/session.rs"]
    harness["Routine harness<br/>run_routine, Rt, subsystem handles<br/>src/routine/"]
    actions["Actions<br/>one struct per operation<br/>src/action/"]
    guarded["GuardedController<br/>remembers the state of the tip,<br/>asks the rules<br/>src/guarded.rs"]
    trait["SpmController trait<br/>the hardware seam<br/>src/spm_controller.rs"]
    nanonis["NanonisController<br/>src/nanonis_controller.rs"]
    mock["MockController<br/>src/mock_controller.rs"]
    instrument[("Nanonis<br/>instrument")]

    gui --> session
    cli -- "control server" --> session
    cd --> session
    tp -- "run_tip_prep" --> harness
    session --> harness
    harness --> actions
    actions --> guarded --> trait
    trait --> nanonis
    trait --> mock
    nanonis -- "nanonis-rs over TCP" --> instrument
```

| Layer | What it owns |
|---|---|
| **Binaries** | Argument parsing and configs. `rusty-tip-gui` and the `rusty-tip serve` command run a `Session` on its own thread; the `rusty-tip` CLI talks to that thread through a loopback control server. `tip-prep` is the direct path: one controller, one run, no session. |
| **Session** | One connection: connect, load the preset files, build the signal registry, start the data stream, then run `Job`s one after another, each with its own log. |
| **Routine harness** | One run: setup, the routine body, cleanup that always runs, budgets, stop requests. `Rt` hands out subsystem handles (`bias`, `z`, `signals`, `motor`, `scan`, `drift`, `multi_pass`, `presets`). See [The routine harness](library.md#the-routine-harness). |
| **`GuardedController`** | What is known about the tip, from every command that goes through. See [What is known about the tip](library.md#what-is-known-about-the-tip). |
| **Actions** | One struct per operation, with its required capabilities and its events. An implementation detail: routines reach them through the handles. |
| **`SpmController`** | Vendor-neutral operations and a capability set. `NanonisController` implements it over TCP; `MockController` in memory, with a simulated tip and fault injection. |

The reference routines are `TipPrep` (`src/tip_prep/runner.rs`) and `DriftRoutine` (`src/drift.rs`).
Workbench tools such as tip prep and drift are `Job`s that build a routine and hand it to `run_routine`.

Some tools never touch hardware: `rt-log` reads finished logs (`src/experiment_log/reader.rs`), [`cuox-finder`](cuox-finder.md) runs an image analyzer on a file, and `const-distance plan` is pure geometry ([constant-distance scanning](const-distance-scan.md)).

## Two paths to the instrument

`NanonisController` holds two separate TCP connections:

- **Commands** go through the nanonis-rs client: request, response.
  Set the bias, start a scan, read one signal value.
- **The data stream** is the Nanonis TCP Logger, configured over the command connection and then read on its own socket by a background thread (`BufferedTCPReader`), which keeps a rolling buffer of timestamped samples.

A stable read uses both.
The command starts something, the stream supplies the samples that came after it:

```mermaid
sequenceDiagram
    participant R as Routine
    participant H as Signals handle
    participant N as NanonisController
    participant C as Nanonis<br/>(command port)
    participant B as BufferedTCPReader<br/>(thread)
    participant L as Nanonis<br/>(TCP Logger port)

    Note over N,L: at connect: start_streaming
    N->>C: configure TCP Logger
    N->>B: spawn reader
    N->>C: start TCP Logger
    loop continuously
        L-->>B: sample frames
        B->>B: append to buffer
    end

    R->>H: read_stable(freq shift)
    H->>N: samples after now
    N->>B: get_data_since(t)
    B-->>N: window of samples
    N-->>H: values
    H->>H: noise, slope, frozen gates
    H-->>R: Δf
```

Signal names, Nanonis indices and stream columns are joined in the `SignalRegistry` (`src/signal_registry.rs`): a routine asks for `"freq shift"` and gets a `SignalIndex`, and the controller knows which stream column carries it.
A signal that is not on the stream, or any signal when there is no stream at all (a controller built without `start_streaming`), is polled over the command connection by the same calls, and its drift is judged at the rate the polling reached.

## Where the log comes from

```mermaid
flowchart LR
    act["actions<br/>started / completed / failed"] --> bus
    rt["Rt::emit<br/>typed routine events"] --> bus
    harness["harness<br/>routine/finished, stream_dump, ..."] --> bus
    session["Session<br/>run_started, run_finished"] --> bus
    bus(["EventBus"]) --> file["FileLogger<br/>JSONL per run"]
    bus --> console["ConsoleLogger<br/>stderr"]
    bus --> chan["ChannelForwarder<br/>GUI live view"]
```

Everything observable is an `Event` on an `EventBus`, which calls each attached observer in turn.
A `Session` builds a fresh bus per job with a `FileLogger`, so every run gets one self-describing JSONL file; the workbench adds a `ChannelForwarder` for its live view.
The format is in [experiment-log.md](experiment-log.md), and `rt-log` reads it back.

## Module map

| Module | Purpose |
|---|---|
| `spm_controller` | the hardware trait, `Capability`, stream snapshots |
| `guarded` | `GuardedController`, which every routine runs on and which remembers the state of the tip and asks the rules; `ContactCheck` |
| `rules` | What is never done to a tip: the rules a command is checked against |
| `nanonis_controller` | `SpmController` over nanonis-rs, plus the data stream |
| `mock_controller` | in-memory `SpmController`; `sim` reproduces instrument behaviour |
| `loop_model` | the Z feedback-loop model the mock runs |
| `action` | `Action` trait and one struct per operation |
| `routine` | the harness: `Routine`, `Rt`, `run_routine`, `Outcome`, `ExitPolicy`, `RunSetup` |
| `session` | connection + job runner + session thread |
| `tip_prep` | the tip-preparation routine, its pulse strategies, reload and events |
| `pickup` | the pickup routine: its transition table, its states on the instrument, finding bands, events |
| `o_tip` | the job that joins tip prep and pickup, and its config |
| `drift` | Z-drift measurement and compensation as a routine |
| `controllers` | feedback-loop parameter sets (Z, PLL) and their jobs |
| `operating_point` | named loop settings + bias + scan frame, capture and apply |
| `multi_pass` | read and write Nanonis `.mpas` multi-pass files |
| `analyzer` | image analysis: `cuox_rows`, `rolling_ellipsoid` |
| `export` | GSF and XYZ/table writers |
| `control` | the JSON request/reply interface and its loopback server |
| `event` | `Event`, `EventBus`, observers |
| `experiment_log` | the JSONL log: schema, header, reader |
| `signal_registry` | signal name ↔ Nanonis index ↔ stream column |
| `config` | the TOML `AppConfig` and its loaders |
| `shutdown` | `ShutdownFlag`, cooperative cancellation |
| `spm_error` | `SpmError` |
| `types`, `controller_types` | shared value types and config enums |
| `plotting` | terminal plots |

## Where to start reading

- A routine end to end: `src/tip_prep/runner.rs`, with [how tip preparation works](tip-prep/algorithm.md) beside it.
- The harness: `src/routine/mod.rs` (`run_routine`) and `src/routine/rt.rs`.
- The hardware seam: `src/spm_controller.rs`, then `MockController` for a small implementation.
- How the workbench drives it all: `Session::run` in `src/session.rs`.
