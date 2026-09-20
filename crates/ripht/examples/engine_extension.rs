//! Register two statically linked extensions, print their registration order and
//! assert that a dependency registers before its dependent, then build a set
//! that validation refuses and print the error code.
//!
//! This example needs no PHP runtime. Run from the workspace root:
//! `cargo run -p ripht --example engine_extension --no-default-features --features extension --locked --offline`

use ripht::extension::{
    EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName, ExtensionRegistry,
    ExtensionSet, ExtensionVersion,
};

struct Named {
    name: &'static str,
    requires: Option<&'static str>,
}

impl EngineExtension for Named {
    fn descriptor(&self) -> ExtensionDescriptor {
        let descriptor = ExtensionDescriptor::new(
            ExtensionName::new(self.name).expect("the extension name is valid"),
            ExtensionVersion::new(1, 0, 0),
        );

        match self.requires {
            Some(required) => descriptor.requires(
                ExtensionName::new(required).expect("the extension name is valid"),
                ExtensionVersion::new(1, 0, 0),
            ),
            None => descriptor,
        }
    }

    fn register(&self, _registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        Ok(())
    }
}

fn main() -> Result<(), ExtensionError> {
    let registered = ExtensionSet::default()
        .extension(Named {
            name: "metrics",
            requires: Some("logging"),
        })
        .extension(Named {
            name: "logging",
            requires: None,
        })
        .build()?;

    let mut order = Vec::new();

    for descriptor in registered.descriptors() {
        println!("{} {}", descriptor.name(), descriptor.version());

        order.push(descriptor.name().to_string());
    }

    // `metrics` was added first, but it requires `logging`, so `logging`
    // registers before it. The panic here fails the workspace gate, which runs
    // this example, if that dependency ordering regresses.
    assert_eq!(order, ["logging", "metrics"]);

    let refused = ExtensionSet::default()
        .extension(Named {
            name: "metrics",
            requires: Some("logging"),
        })
        .build()
        .expect_err("a set that lacks `logging` is refused");

    println!("{}: {refused}", refused.code());

    Ok(())
}
