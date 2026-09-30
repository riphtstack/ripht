//! The test offload jobs, contributed by [`OffloadJobs`].
//!
//! Test policy only: the ripht-php `offload` stage calls these to drive every reply
//! the floor can send. They never belong in `ripht` or the `ripht` binary.
//!
//! ```text
//! reverse   the input, reversed
//! fail      an error naming the input
//! panic     a panic
//! sleep     sleeps the input's ASCII milliseconds, then answers the input
//! size      the input's ASCII byte count of the i % 251 pattern
//! ```

use std::thread;
use std::time::Duration;

use ripht::advanced::extension::OffloadJob;
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionVersion,
};

/// The jobs, by the name PHP calls them.
const JOBS: [(&str, OffloadJob); 5] = [
    ("reverse", reverse),
    ("fail", fail),
    ("panic", panic),
    ("sleep", sleep),
    ("size", size),
];

/// Contributes the test offload jobs. It requires the runtime floor, which is what
/// lets PHP call them.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OffloadJobs;

impl EngineExtension for OffloadJobs {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("ripht-test-offload").expect("the extension name is valid"),
            ExtensionVersion::new(1, 0, 0),
        )
        .declares(Capability::Offload)
        .requires(
            ExtensionName::new("ripht-runtime-floor").expect("the floor's name is valid"),
            ExtensionVersion::new(1, 0, 0),
        )
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        let mut offload = registry.offload()?;

        for (name, job) in JOBS {
            offload.job(name, job)?;
        }

        Ok(())
    }
}

fn reverse(input: &[u8]) -> Result<Vec<u8>, String> {
    Ok(input.iter().rev().copied().collect())
}

fn fail(input: &[u8]) -> Result<Vec<u8>, String> {
    Err(format!("refused {}", String::from_utf8_lossy(input)))
}

fn panic(_input: &[u8]) -> Result<Vec<u8>, String> {
    panic!("the panic test job panicked");
}

fn sleep(input: &[u8]) -> Result<Vec<u8>, String> {
    thread::sleep(Duration::from_millis(number(input)?));

    Ok(input.to_vec())
}

fn size(input: &[u8]) -> Result<Vec<u8>, String> {
    let length = usize::try_from(number(input)?).map_err(|error| error.to_string())?;

    Ok((0..length).map(|index| (index % 251) as u8).collect())
}

/// The input as an ASCII decimal number.
fn number(input: &[u8]) -> Result<u64, String> {
    std::str::from_utf8(input)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| format!("not a number: {}", String::from_utf8_lossy(input)))
}
