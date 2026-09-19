# rgping

Live latency graph in your terminal — a Rust take on `gping`, with loss you can
actually see.

![Screenshot](rgping.png)

```
┌ Targets ─────────────────────────────────────────────────────────────────────┐
│rgping  1.1.1.1   8.8.8.8   tcp://example.com:443                             │
└──────────────────────────────────────────────────────────────────────────────┘
┌ Latency — 23:31:50 ──────────────────────────────────────────────────────────┐
│240    │ms                            ⡠⠒⠒⢆  ⣀⠤⠒⠒⠉⢆⣀⣀⡀ ⣀⠤⢄⣀⣀  ⢀⡠⠤⠤⠤⠤⠔⢢⢀⡠⠔⠒⠒⠢⢄   ⡠⠚⡄│
│120    │        ⢀⢆          ⢸ ⠘⡄      ⢠⠃⡇             ⡄      ⢰⡇               │
│0.00   │⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⡀ ⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⣀⡀│
│       └──────────────────────────────────────────────────────────────────────│
│23:31:30                          23:31:40                            23:31:50│
└──────────────────────────────────────────────────────────────────────────────┘
┌ Stats — loss window/total — ? keys — q quit ─────────────────────────────────┐
│1.1.1.1               12.4  avg   12.1  min   8.10  max   40.2  loss 0%/0%    │
│8.8.8.8               85.5  avg    105  min   34.7  max    218  loss 0%/2%    │
└──────────────────────────────────────────────────────────────────────────────┘
```

## Features

- **Four kinds of probe**: ICMP, TCP connect, HTTP(S) request, or any command
  you can name — mix them in one chart.
- **Loss is visible**: a dropped packet breaks the trace and leaves a red mark
  on the floor of the chart, instead of a line drawn straight over the outage.
- **The graph fits the data**: the window scrolls with wall-clock time and the
  latency axis fits what is on screen, with an optional logarithmic scale so a
  1 ms LAN and a 300 ms satellite link are readable together.
- **Errors are named**: a typo'd hostname, a refused port or an unreachable
  network reads as itself, not as anonymous packet loss.
- **Scriptable**: `--count`, `--deadline`, a ping-style summary on exit, and a
  non-zero exit status when a target never answered.
- **Logging and alerting**: append every sample to CSV or JSONL, and run a hook
  when latency or loss crosses a threshold.
- **Works on plain terminals**: `--ascii` draws with nothing but ASCII, for
  consoles that are not UTF-8.

## Install

```bash
cargo install --path .
```

### Debian package

```bash
cargo install cargo-deb
cargo deb
```

## Usage

```bash
rgping example.com
rgping 1.1.1.1 8.8.8.8 9.9.9.9
```

### Target kinds

| Spec | What it measures |
| --- | --- |
| `example.com` | ICMP echo round trip (default) |
| `tcp://example.com:443` | TCP handshake time |
| `https://example.com/health` | connect + TLS + time to the response status line |
| `cmd:curl -sS https://example.com` | wall-clock time of the command |
| `@hosts.txt` | every target listed in the file, one per line (`#` comments) |

```bash
rgping 1.1.1.1 tcp://example.com:443 https://example.com/health
rgping --cmd 'dig +short example.com'
```

An HTTP target counts as answered when the status code is below 400; anything
else is reported as `HTTP 503` and the like. HTTPS support comes from the
default `tls` feature — build with `--no-default-features` for a slimmer binary
without it.

### Keys

| Key | Action |
| --- | --- |
| `space` | pause and resume, freezing the window |
| `r` | reset all statistics |
| `l` | linear or logarithmic latency axis |
| `0` | fit the axis to the data, or start it at zero |
| `a` | unicode or ASCII drawing |
| `1`–`9` | show or hide one target |
| `?` | key help |
| `q`, `Esc`, `Ctrl-C` | quit |

### Options

```
-i, --interval <MS>       time between probes (default 1000)
-t, --timeout <MS>        per-probe timeout (default 1000)
-W, --window <SECONDS>    seconds of history on screen (default 120)
-c, --count <N>           stop after N probes per target
-w, --deadline <SECONDS>  stop after N seconds
-4 / -6                   resolve to IPv4 / IPv6 only
-s, --size <BYTES>        ICMP payload size
    --ttl <HOPS>          IP time-to-live
-I, --interface <IFACE>   bind probes to an interface
    --backend <KIND>      system (default) or icmp
    --ascii               draw with ASCII only
-l, --log-scale           logarithmic latency axis
    --zero                start the latency axis at zero
    --no-tui              print samples instead of drawing
-o, --output <PATH>       append samples to a CSV or JSONL file
    --output-format <F>   force csv or jsonl
    --alert-ms <MS>       alert above this latency
    --alert-loss <PCT>    alert above this recent loss
    --on-alert <COMMAND>  run a command on every alert transition
    --config <PATH>       use this config file
    --no-config           ignore the config file
```

### Logging and alerts

```bash
rgping --no-tui -o latency.csv 1.1.1.1 | logger -t rgping
rgping --alert-ms 200 --alert-loss 10 \
       --on-alert 'notify-send rgping "$RGPING_MESSAGE"' 1.1.1.1
```

An alert fires only after several consecutive bad samples and clears only after
several consecutive good ones, so a flapping link stays quiet. A firing alert
notifies once; `--alert-repeat <SECONDS>` adds reminders if you want them.

The hook is run through the shell with the event in its environment:
`RGPING_TARGET`, `RGPING_KIND` (`latency` or `loss`), `RGPING_STATE`
(`firing`, `reminder` or `resolved`), `RGPING_VALUE`, `RGPING_THRESHOLD` and
`RGPING_MESSAGE`.

### Exit status

| Code | Meaning |
| --- | --- |
| 0 | every target answered at least once |
| 1 | a target never answered |
| 2 | bad arguments, bad config, or a probe that could not start |

### Configuration

Defaults come from `~/.config/rgping/config.toml` (`$XDG_CONFIG_HOME` is
honoured); the command line overrides them.

```toml
interval_ms = 1000
timeout_ms = 1000
window_secs = 120
ascii = false
log_scale = false
zero_based = false

[theme]
good_ms = 50.0        # below this, readings are green
warn_ms = 150.0       # below this, yellow; above, red
palette = ["cyan", "magenta", "#00ff88", "42"]

[alerts]
latency_ms = 200.0
loss_pct = 10.0
loss_samples = 10     # how many recent samples the loss check considers
trigger_after = 3     # consecutive bad samples before firing
clear_after = 3       # consecutive good samples before resolving
repeat_secs = 900
command = "notify-send rgping \"$RGPING_MESSAGE\""
```

An unknown key is an error rather than a silent no-op.

## Platform support

Linux, macOS and the BSDs are supported; Windows should work but is untested.
ICMP targets shell out to the system `ping` by default, which is the only
approach that needs no privileges — rgping knows the iputils, BSD and Windows
flag dialects and enforces its own timeout regardless of which one it is
driving.

`--backend icmp` speaks ICMP directly instead. That needs `CAP_NET_RAW`
(`sudo setcap cap_net_raw+ep $(which rgping)`) or a permissive
`net.ipv4.ping_group_range`; rgping says so up front rather than filling the
chart with failures.

## License

MIT

## Contributing

Pull requests are welcome. For major changes, please open an issue first to
discuss what you would like to change.
