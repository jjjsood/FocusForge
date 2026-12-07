// SPDX-License-Identifier: GPL-3.0-only

//! The algorithm registry: the one list of every
//! [`crate::algorithm::StackAlgorithm`] and
//! [`crate::algorithm::AlignAlgorithm`], through which `focusforge-cli` and
//! the GUI resolve ids and parameter schemas.
//!
//! The list is written in id order, which is the order of every listing. Ids
//! are unique across **both** families: [`find`] takes a bare id with no
//! family qualifier, so a stacking and an alignment algorithm may never share
//! one.

mod error;

pub use error::{Family, LookupError};

use crate::algorithm::{AlignAlgorithm, StackAlgorithm};
use crate::params::ParamDesc;

/// A family-neutral handle onto one registered algorithm, returned by every
/// listing so a caller need not match on family before printing an id, a
/// display name or a schema.
#[derive(Clone, Copy)]
pub enum AlgorithmRef {
    Stack(&'static dyn StackAlgorithm),
    Align(&'static dyn AlignAlgorithm),
}

impl std::fmt::Debug for AlgorithmRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple(match self {
            AlgorithmRef::Stack(_) => "Stack",
            AlgorithmRef::Align(_) => "Align",
        })
        .field(&self.id())
        .finish()
    }
}

impl AlgorithmRef {
    pub fn id(&self) -> &'static str {
        match self {
            AlgorithmRef::Stack(a) => a.id(),
            AlgorithmRef::Align(a) => a.id(),
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            AlgorithmRef::Stack(a) => a.display_name(),
            AlgorithmRef::Align(a) => a.display_name(),
        }
    }

    pub fn params(&self) -> &'static [ParamDesc] {
        match self {
            AlgorithmRef::Stack(a) => a.params(),
            AlgorithmRef::Align(a) => a.params(),
        }
    }

    pub fn family(&self) -> Family {
        match self {
            AlgorithmRef::Stack(_) => Family::Stack,
            AlgorithmRef::Align(_) => Family::Align,
        }
    }

    pub fn test_only(&self) -> bool {
        match self {
            AlgorithmRef::Stack(a) => a.test_only(),
            AlgorithmRef::Align(a) => a.test_only(),
        }
    }

    pub fn is_default(&self) -> bool {
        match self {
            AlgorithmRef::Stack(a) => a.is_default(),
            AlgorithmRef::Align(a) => a.is_default(),
        }
    }

    /// Whether this algorithm is a specialist choice: front ends list it after
    /// the others. Alignment algorithms are never advanced as a whole; their
    /// parameters carry the flag.
    #[cfg(feature = "test-algorithms")]
    pub fn advanced(&self) -> bool {
        match self {
            AlgorithmRef::Stack(a) => a.advanced(),
            AlgorithmRef::Align(_) => false,
        }
    }
}

/// The algorithm of `family` to use when a caller names none: among the
/// entries that are not test-only, the one marked [`AlgorithmRef::is_default`],
/// else the sole entry. Several unmarked entries, or several marked ones,
/// are refused naming the candidates; id order never settles it.
fn default_in(entries: &[AlgorithmRef], family: Family) -> Result<AlgorithmRef, LookupError> {
    let real: Vec<AlgorithmRef> = entries
        .iter()
        .copied()
        .filter(|e| e.family() == family && !e.test_only())
        .collect();
    let marked: Vec<AlgorithmRef> = real.iter().copied().filter(|e| e.is_default()).collect();
    let candidates = match (marked.as_slice(), real.as_slice()) {
        ([one], _) => return Ok(*one),
        ([], [only]) => return Ok(*only),
        ([], all) => all,
        (several, _) => several,
    };
    Err(LookupError::NoDefault {
        family,
        candidates: candidates.iter().map(|e| e.id().to_string()).collect(),
    })
}

/// Every algorithm, in id order.
static ALGORITHMS: &[AlgorithmRef] = &[
    AlgorithmRef::Stack(&crate::fuse::depth_map::DepthMap),
    #[cfg(feature = "test-algorithms")]
    AlgorithmRef::Align(&crate::test_algorithms::DummyAlign),
    #[cfg(feature = "test-algorithms")]
    AlgorithmRef::Stack(&crate::test_algorithms::DummyStack),
    AlgorithmRef::Stack(&crate::fuse::laplacian::Laplacian),
    AlgorithmRef::Align(&crate::align::PyramidalEcc),
    AlgorithmRef::Stack(&crate::fuse::weighted_average::WeightedAverage),
];

/// Every registered algorithm of either family, by id.
pub fn algorithms() -> Vec<AlgorithmRef> {
    ALGORITHMS.to_vec()
}

/// Every registered stacking algorithm, by id.
pub fn stack_algorithms() -> Vec<&'static dyn StackAlgorithm> {
    ALGORITHMS
        .iter()
        .filter_map(|entry| match entry {
            AlgorithmRef::Stack(a) => Some(*a),
            AlgorithmRef::Align(_) => None,
        })
        .collect()
}

/// Every registered alignment algorithm, by id.
pub fn align_algorithms() -> Vec<&'static dyn AlignAlgorithm> {
    ALGORITHMS
        .iter()
        .filter_map(|entry| match entry {
            AlgorithmRef::Align(a) => Some(*a),
            AlgorithmRef::Stack(_) => None,
        })
        .collect()
}

/// Resolves a bare id, in either family. `Unknown` only when the id is in
/// neither family; an id that exists in the other family is never reported
/// as unknown.
pub fn find(id: &str) -> Result<AlgorithmRef, LookupError> {
    ALGORITHMS
        .iter()
        .copied()
        .find(|a| a.id() == id)
        .ok_or_else(|| LookupError::Unknown {
            id: id.to_string(),
            known: ALGORITHMS.iter().map(|a| a.id().to_string()).collect(),
        })
}

/// Resolves `id` as a stacking algorithm. An id registered as an alignment
/// algorithm is [`LookupError::WrongFamily`], never [`LookupError::Unknown`].
pub fn find_stack(id: &str) -> Result<&'static dyn StackAlgorithm, LookupError> {
    match find(id)? {
        AlgorithmRef::Stack(a) => Ok(a),
        AlgorithmRef::Align(_) => Err(LookupError::WrongFamily {
            id: id.to_string(),
            actual: Family::Align,
            wanted: Family::Stack,
        }),
    }
}

/// Resolves `id` as an alignment algorithm. An id registered as a stacking
/// algorithm is [`LookupError::WrongFamily`], never [`LookupError::Unknown`].
pub fn find_align(id: &str) -> Result<&'static dyn AlignAlgorithm, LookupError> {
    match find(id)? {
        AlgorithmRef::Align(a) => Ok(a),
        AlgorithmRef::Stack(_) => Err(LookupError::WrongFamily {
            id: id.to_string(),
            actual: Family::Stack,
            wanted: Family::Align,
        }),
    }
}

/// The stacking algorithm to use when the caller names none; the rule is
/// [`default_align`]'s.
pub fn default_stack() -> Result<&'static dyn StackAlgorithm, LookupError> {
    match default_in(ALGORITHMS, Family::Stack)? {
        AlgorithmRef::Stack(a) => Ok(a),
        AlgorithmRef::Align(_) => unreachable!("default_in keeps only the requested family"),
    }
}

/// The alignment algorithm to use when the caller names none: the one
/// non-test-only entry marked default, else the sole non-test-only
/// one; otherwise [`LookupError::NoDefault`].
pub fn default_align() -> Result<&'static dyn AlignAlgorithm, LookupError> {
    match default_in(ALGORITHMS, Family::Align)? {
        AlgorithmRef::Align(a) => Ok(a),
        AlgorithmRef::Stack(_) => unreachable!("default_in keeps only the requested family"),
    }
}

#[cfg(test)]
mod tests;
