# Lore Server

The Lore Server provides the backend service for Lore

## Features

- **Content-Addressable Storage**: Storage of immutable data with deduplication and isolation
- **Mutable Store**: Branch and reference management
- **Distributed Locking**: Concurrent access control for collaborative workflows
- **Plugin System**: Modular architecture for storage backends and topology discovery
- **Hook System**: Extensible event processing for compliance and notifications

## Quick Start

### Running the Server

Run these from the repository's root: `scripts/lore-crate-flags/cargo.py` builds through the
compiler wrapper, as [running-tests.md](../docs/developing/code-standards/running-tests.md) describes, and runs
the server there, so a relative `--config` or `LORE_CONFIG_PATH` is a path from the root.

```bash
# Using default configuration
python3 scripts/lore-crate-flags/cargo.py run --bin loreserver

# With custom configuration path
LORE_CONFIG_PATH=/etc/lore python3 scripts/lore-crate-flags/cargo.py run --bin loreserver

# With environment-specific config
LORE_ENV=production python3 scripts/lore-crate-flags/cargo.py run --bin loreserver
```

### Configuration

Configuration is TOML-based and applied in the following order (later sources win):

1. **Compiled-in defaults** — `config/default.toml` is baked into the binary at compile time. The server starts with sensible defaults even with no config files on disk.
2. **On-disk `default.toml`** — if `{config_path}/default.toml` exists it is layered on top, letting operators override compiled-in defaults without a rebuild.
3. **Environment config** — `{config_path}/{LORE_ENV}.toml` (optional)
4. **Regional override** — `{config_path}/{LORE_ENV}_{LORE_PLATFORM_REGION}.toml` (optional)
5. **Local overrides** — `{config_path}/local.toml` (optional)
6. **Environment variables** — prefixed with `LORE__`, using `__` as separator

`config_path` defaults to `lore-server/config` and can be overridden with `--config` or `LORE_CONFIG_PATH`. All on-disk files are optional.

See the `examples/` directory for complete configuration examples:
- `config-local.toml` - Local storage with fixed topology
- `config-aws.toml` - AWS (S3 + DynamoDB) storage
- `config-consul.toml` - Consul service discovery
- `config-hooks.toml` - Hook configuration examples

## Plugin System

The Lore Server uses a plugin system for swappable storage backends and topology discovery.

### Architecture

```
PluginRegistry
├── Immutable Store Plugins
├── Mutable Store Plugins
├── Lock Store Plugins
└── Topology Plugins
```

### Plugin Types

| Type | Description | Available Plugins |
|------|-------------|-------------------|
| **Immutable Store** | Storage for content-addressable fragments | `aws` |
| **Mutable Store** | Storage for branches and references | `aws` |
| **Lock Store** | Distributed locking mechanism | `dynamodb` |
| **Topology** | Peer discovery for replication | `consul` |

### Configuration Format

Plugins are configured via the `[plugins.X]` sections in your TOML configuration:

```toml
# Select the topology provider
[topology]
provider = "consul"
# This server's own address:port, which the fixed and consul topologies require
self_address = "10.0.1.5:41340"

# Plugin-specific configuration
[plugins.consul]
address = "http://consul.service.consul:8500"
service_name = "lore-server"
poll_interval_secs = 30
```

### Creating a New Plugin

#### Step 1: Create the Plugin File

Create a new file in `src/plugins/` (e.g., `my_plugin.rs`):

```rust
use std::sync::Arc;
use serde::Deserialize;
use crate::plugins::{PluginRegistry, PluginError, TopologyPluginContext, TopologyPluginFactory, plugin_config_error};
use lore_revision::cluster::topology::Topology;

// Configuration structure
#[derive(Debug, Clone, Deserialize)]
pub struct MyPluginConfig {
    pub setting1: String,
    pub setting2: u64,
}

// Plugin factory
pub struct MyTopologyPluginFactory;

impl TopologyPluginFactory for MyTopologyPluginFactory {
    fn name(&self) -> &'static str {
        "my_plugin"
    }

    fn create(
        &self,
        config: &toml::Value,
        context: &TopologyPluginContext,
    ) -> Result<Arc<dyn Topology + Send + Sync>, PluginError> {
        // `context.self_address` is this server's own address:port, to leave out of the peers.
        let config: MyPluginConfig = config.clone().try_into()
            .map_err(|e| plugin_config_error(self.name(), format!("Config error: {e}")))?;

        // Create and return your topology implementation
        Ok(Arc::new(MyTopology::new(config)))
    }
}

// Registration function
pub fn register(registry: &mut PluginRegistry) {
    registry.register_topology_plugin(Box::new(MyTopologyPluginFactory));
}
```

#### Step 2: Build and Use

The `build.rs` script automatically discovers and registers plugins. After adding your file, rebuild and configure:

```toml
[topology]
provider = "my_plugin"

[plugins.my_plugin]
setting1 = "value"
setting2 = 42
```

## Hook System

Hooks run custom logic at points in the server's lifecycle.

### Hook Points

| Hook Point | Operation |
|------------|-----------|
| `BranchPush` | A push to a branch |
| `BranchCreate` | The creation of a branch |
| `BranchDelete` | The deletion of a branch |
| `RepositoryCreate` | The creation of a repository |
| `Obliterate` | The obliteration of content |
| `Lock` | An acquisition that grants a branch new locks (post-handlers only) |
| `StorageUsage` | A report of one user's storage traffic in one repository (post-handlers only) |

A hook's pre-handler runs before the operation and can refuse it. Its post-handler runs after the operation succeeds, without delaying the response.

### Hook Configuration

The server includes the `command` hook, which runs an external program with the operation's inputs as arguments:

```toml
[hooks.command]
enabled = true

[[hooks.command.run]]
hook_points = ["BranchPush"]
handler = "pre"
program = "/usr/local/bin/check-push"
args = ["repository={repository}", "branch={metadata:branch_name}"]
```

Set `enabled = true` in a settings file: an environment variable can't enable a hook. See [Hook system config](../docs/reference/lore-server-config.md#hook-system-config) for every field and `examples/config-hooks.toml` for a commented example.

### Creating a New Hook

#### Step 1: Create the Hook File

Create a new file in `src/hooks/` (for example, `my_hook.rs`):

```rust
use crate::hooks::{
    Hook, HookContext, HookError, HookFactory, HookPoint, HookRegistrationContext, HookRegistry,
};

// Hook implementation
pub struct MyHook {
    config: MyHookConfig,
}

#[lore_macro::async_trait_impl]
impl Hook for MyHook {
    fn name(&self) -> &'static str {
        "my_hook"
    }

    // The points at which the dispatcher calls this hook's handlers.
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::BranchPush, HookPoint::BranchCreate]
    }

    async fn pre_handler(&self, ctx: &HookContext) -> Result<(), HookError> {
        // Your hook logic
        // Return Err to veto the operation
        Ok(())
    }
}

// Factory for creating hook instances
pub struct MyHookFactory;

impl HookFactory for MyHookFactory {
    fn name(&self) -> &'static str {
        "my_hook"
    }

    // `config` is the `[hooks.my_hook]` table without `enabled`.
    fn create(&self, config: &toml::Value) -> Result<Box<dyn Hook>, HookError> {
        let config: MyHookConfig = config
            .clone()
            .try_into()
            .map_err(|e| HookError::config_error("my_hook", e.to_string()))?;
        Ok(Box::new(MyHook { config }))
    }
}

// Registration, called at startup through the `register_all_hooks()` that build.rs generates
pub fn register(registry: &mut HookRegistry, _ctx: &HookRegistrationContext) {
    registry.register_hook(Box::new(MyHookFactory));
}
```

## Development

### Building

Run this from the repository's root. It builds on the `dev` profile, through the compiler wrapper:

```bash
python3 dev.py build -p lore-server
```

### Running Tests

The crate's tests are the package `lore-server-tests`, in `tests/`, so that a test build never
builds the `loreserver` binary. `cargo test -p lore-server` runs none of them. Run these from the
repository's root: `scripts/lore-crate-flags/cargo.py` builds through the compiler wrapper, as
[running-tests.md](../docs/developing/code-standards/running-tests.md) describes.

```bash
# All tests
python3 scripts/lore-crate-flags/cargo.py test -p lore-server-tests

# Specific test modules
python3 scripts/lore-crate-flags/cargo.py test -p lore-server-tests --test unit plugins
python3 scripts/lore-crate-flags/cargo.py test -p lore-server-tests --test unit topology
python3 scripts/lore-crate-flags/cargo.py test -p lore-server-tests --test unit hooks

# The tests of `grpc`, a test binary of their own
python3 scripts/lore-crate-flags/cargo.py test -p lore-server-tests --test unit_grpc grpc::

# The tests with Oodle, the tests of the Oodle ingress among them
python3 scripts/lore-crate-flags/cargo.py test -p lore-server-tests --features oodle
```

### Code Generation

The `build.rs` script generates:
- `src/plugins/mod.rs` - Plugin registration and module declarations
- `src/hooks/mod.rs` - Hook registration and module declarations

These files are regenerated on each build to discover new plugins/hooks automatically.

## Architecture

```
lore-server/
├── src/
│   ├── bin/loreserver/      # Server binary
│   │   ├── main.rs        # Entry point
│   │   └── settings.rs    # Configuration handling
│   ├── plugins/           # Plugin system
│   │   ├── mod.rs         # Auto-generated plugin registration
│   │   ├── traits.rs      # Plugin traits and errors
│   │   ├── registry.rs    # Plugin registry
│   │   ├── aws.rs         # AWS store plugins
│   │   ├── local.rs       # Local store plugins
│   │   ├── hashicorp.rs   # Consul topology plugin
│   │   └── fixed.rs       # Fixed topology plugin
│   ├── hooks/             # Hook system
│   │   ├── mod.rs         # Auto-generated hook registration
│   │   ├── traits.rs      # Hook traits
│   │   ├── registry.rs    # Hook registry
│   │   ├── context.rs     # Hook context
│   │   ├── dispatch.rs    # Hook dispatcher
│   │   └── command.rs     # Command hook
│   ├── grpc/              # gRPC services
│   ├── http/              # HTTP endpoints
│   ├── quic/              # QUIC protocol
│   ├── store/             # Store utilities
│   ├── lock/              # Lock store
│   └── topology.rs        # Topology configuration
├── examples/              # Configuration examples
├── config/                # Default configuration files
└── build.rs               # Code generation
```
