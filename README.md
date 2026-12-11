# TREV Dashboard

A Rust and Slint dashboard for the TREV Raspberry Pi.

From the repository root, run the dashboard with the default configuration:

```sh
cargo run --release --locked
```

The dashboard loads `config/config.json` and its sibling `dbc_catalog.json`. Pass a different configuration with `cargo run --release --locked -- path/to/config.json`.

On Linux, the dashboard uses Slint's LinuxKMS software renderer and configures `can0` and `can1` at 500 kbit/s during startup. Both interfaces must exist, and the process needs permission to configure them.
