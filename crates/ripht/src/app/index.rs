use std::sync::PoisonError;

use crate::app::App;
use crate::ast::{ProjectIndex, VendorScope};
use crate::{Result, SourceEngine};

/// Whether [`App::index_with`] reuses a cached source index or re-parses from disk.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IndexRefresh {
    /// Reuse the cached index when the project's PHP files and descriptor are unchanged.
    #[default]
    Reuse,
    /// Re-parse every indexed PHP file from disk even when nothing changed.
    Rebuild,
}

impl App {
    /// Parses the project's PHP files into a [`ProjectIndex`] without running PHP.
    ///
    /// Indexes PHP files under [`App::root`] while skipping `vendor/`, so it
    /// works even before `composer install`. The index records declarations
    /// (classes, interfaces, traits, enums, functions, constants, methods, and
    /// properties), type relationships, syntactic references, and parse errors.
    /// Calling `index()` again reuses the cached snapshot while files are
    /// unchanged; call [`App::index_with`] with [`IndexRefresh::Rebuild`] to
    /// force a fresh parse.
    ///
    /// Available on macOS and Linux with the `ast` feature; does not require a
    /// linked PHP build.
    ///
    /// ```rust,no_run
    /// use ripht::App;
    /// use ripht::ast::DeclarationKind;
    ///
    /// let index = App::discover("hello")?.index()?;
    /// for func in index.declarations_of_kind(DeclarationKind::Function) {
    ///     println!("{}() at line {}", func.name, func.span.start_line);
    /// }
    /// # Ok::<(), ripht::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`Error::Source`](crate::Error::Source) if the project root
    /// cannot be scanned or parsed.
    pub fn index(&self) -> Result<ProjectIndex> {
        self.index_with(IndexRefresh::Reuse)
    }

    /// Parses the project's PHP files into a [`ProjectIndex`] using an explicit
    /// [`IndexRefresh`] policy.
    ///
    /// Pass [`IndexRefresh::Reuse`] to reuse an up-to-date cached snapshot, or
    /// [`IndexRefresh::Rebuild`] to re-parse all project files from disk.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Source`](crate::Error::Source) if the project root
    /// cannot be scanned or parsed.
    pub fn index_with(&self, refresh: IndexRefresh) -> Result<ProjectIndex> {
        let engine = {
            let mut cached = self.source.lock().unwrap_or_else(PoisonError::into_inner);
            match cached.as_ref().filter(|engine| engine.is_current_process()) {
                Some(engine) => engine.clone(),
                None => {
                    let engine = SourceEngine::builder().build()?;
                    *cached = Some(engine.clone());
                    engine
                }
            }
        };

        let descriptor = Some(self.fingerprint().as_str());
        let index = match refresh {
            IndexRefresh::Reuse => engine.index(self.root(), VendorScope::Exclude, descriptor)?,
            IndexRefresh::Rebuild => {
                engine.refresh_index(self.root(), VendorScope::Exclude, descriptor)?
            }
        };
        Ok(index)
    }
}
