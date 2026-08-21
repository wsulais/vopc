// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

/// An axis-aligned box, in a stated frame or in the file's own.
///
/// There is no `Default` and there are no public fields, deliberately. If an unchecked
/// constructor were the easy one, every caller would get it by accident and the frame would
/// mean nothing.
///
/// Axis order is x, y, z — the position column's own field order, which for a geographic
/// system means longitude before latitude, contrary to the order EPSG declares for such
/// systems. Stated rather than assumed: a box whose meaning depends on the file is ambiguous
/// at every call site.
#[derive(Debug, Clone, PartialEq)]
pub struct Bounds {
    crs: Option<String>,
    min: [f64; 3],
    max: [f64; 3],
}

impl Bounds {
    /// A box in a stated reference system, checked against the file's.
    ///
    /// The check is identity, not equivalence. Deciding that two identifiers denote one system
    /// needs a reference database this crate does not carry, so a difference is refused rather
    /// than guessed at — wrong only in the safe direction.
    #[must_use]
    pub fn in_crs(crs: impl Into<String>, min: [f64; 3], max: [f64; 3]) -> Self {
        Self { crs: Some(crs.into()), min, max }
    }

    /// A box the caller asserts is already in the file's reference system.
    ///
    /// This is how a caller who knows two systems agree says so, at the call site rather than
    /// inside a comparison the reader guessed at.
    #[must_use]
    pub fn in_file_crs(min: [f64; 3], max: [f64; 3]) -> Self {
        Self { crs: None, min, max }
    }

    #[must_use]
    pub fn min(&self) -> [f64; 3] {
        self.min
    }

    #[must_use]
    pub fn max(&self) -> [f64; 3] {
        self.max
    }

    /// The stated reference system, or `None` where the caller asserted the file's.
    #[must_use]
    pub fn crs(&self) -> Option<&str> {
        self.crs.as_deref()
    }
}

/// Whether results arrive in file row order.
///
/// Ordered delivery is what makes a coarse prefix usable without reading the rest: rows are
/// stored level-ascending, so an ordered result yields every row of a level before any row of
/// the next. That is the property that stands in for a hierarchy traversal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Delivery {
    /// Ascending file row order, hence coarse level first.
    #[default]
    Ordered,
    /// Any order. Avoids head-of-line blocking on a bulk scan.
    Unordered,
}

/// What to read: a level bound, a spatial bound, and a delivery order.
///
/// Empty selects everything, in order.
#[derive(Debug, Clone, Default)]
pub struct Query {
    pub(crate) max_level: Option<u8>,
    pub(crate) bounds: Option<Bounds>,
    pub(crate) delivery: Delivery,
}

impl Query {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Select levels 0 through `k`, which under this profile's ordering is a progressively
    /// denser sample of the whole extent rather than a subset of it.
    #[must_use]
    pub fn level_at_most(mut self, k: u8) -> Self {
        self.max_level = Some(k);
        self
    }

    /// Select points inside `bounds`.
    #[must_use]
    pub fn within(mut self, bounds: Bounds) -> Self {
        self.bounds = Some(bounds);
        self
    }

    /// Ask for a delivery order. [`Delivery::Ordered`] is the default.
    #[must_use]
    pub fn delivered(mut self, delivery: Delivery) -> Self {
        self.delivery = delivery;
        self
    }

    /// The order this query ASKED for.
    ///
    /// Not necessarily the order in force — a reader may serve ordered delivery to a query that
    /// asked for unordered, since ordered satisfies both. Ask the file which it will actually
    /// give you: [`crate::VopcFile::delivery_in_force`].
    #[must_use]
    pub fn requested_delivery(&self) -> Delivery {
        self.delivery
    }
}
