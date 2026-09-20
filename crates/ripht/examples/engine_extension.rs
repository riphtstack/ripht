//! Register two statically linked extensions and print their registration order.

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

    Ok(())
}
