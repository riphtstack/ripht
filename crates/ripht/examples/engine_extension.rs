//! Register two statically linked extensions and print their registration order,
//! then build a set that validation refuses and print the error code.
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

    for descriptor in registered.descriptors() {
        println!("{} {}", descriptor.name(), descriptor.version());
    }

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
