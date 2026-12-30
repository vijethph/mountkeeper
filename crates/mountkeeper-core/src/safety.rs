//! Safety primitives enforced in the core, not just the UI.

use crate::{Error, Result};

pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}
pub fn current_euid() -> u32 {
    rustix::process::geteuid().as_raw()
}
pub fn is_root() -> bool {
    current_euid() == 0
}
pub fn ensure_not_root() -> Result<()> {
    if is_root() {
        Err(Error::RootRefused)
    } else {
        Ok(())
    }
}

/// A session. `--scan-only` sessions can never mint a [`WritePermit`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Session {
    pub scan_only: bool,
}
impl Session {
    pub fn read_only() -> Self {
        Self { scan_only: true }
    }
    pub fn writable_session() -> Self {
        Self { scan_only: false }
    }
    /// Only non-read-only, non-root sessions can create a write permit.
    /// The permit type has no public constructor, so write code cannot be
    /// reached from a scan-only session by construction.
    pub fn permit(&self) -> Result<WritePermit> {
        ensure_not_root()?;
        if self.scan_only {
            return Err(Error::ReadOnly);
        }
        Ok(WritePermit(()))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WritePermit(());
impl WritePermit {
    pub fn check(&self) -> Result<()> {
        ensure_not_root()
    }
}

/// Strip control characters (incl. ESC) so a crafted file name cannot inject
/// terminal escape sequences.
pub fn sanitize_display_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            // C0/C1 controls plus Unicode format/bidi controls that can spoof
            // terminal output (bidi overrides, zero-width, BOM).
            let cp = c as u32;
            let spoofy = c.is_control()
                || (0x202A..=0x202E).contains(&cp)
                || (0x2066..=0x2069).contains(&cp)
                || (0x200B..=0x200F).contains(&cp)
                || (0xFEFF..=0xFEFF).contains(&cp);
            if spoofy { '?' } else { c }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sanitizes_escape_and_controls() {
        assert_eq!(sanitize_display_name("a\x1b[31mb\n"), "a?[31mb?");
    }
    #[test]
    fn scan_only_cannot_mint_permit() {
        if is_root() {
            return;
        }
        assert!(matches!(
            Session::read_only().permit(),
            Err(Error::ReadOnly)
        ));
        assert!(Session::writable_session().permit().is_ok());
    }
}
