// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! Reading VOPC files.
//!
//! Two surfaces over one file, and the choice between them is the consumer's:
//!
//! - [`VopcFile::batches`] yields [`PointBatch`], a struct-of-arrays batch in this profile's
//!   column vocabulary. This is the primitive. It is a thin wrapper over the host's own array
//!   type and [`PointBatch::as_struct`] hands that type back, so a consumer that outgrows this
//!   crate keeps its data and drops the dependency.
//! - [`VopcFile::arrow_batches`] yields Arrow `RecordBatch`es for a consumer that wants Arrow
//!   and nothing else.
//!
//! There is deliberately no interface that iterates points across batches. Per-point external
//! iteration puts the loop in the consumer, so every step re-tests a batch boundary and
//! transposes one row out of column buffers; neither can be hoisted. See
//! `docs/design/vopc-public-api.md`.
//!
//! ## Coordinates
//!
//! A file stores position either as the host's geometry type over `f64` or as fixed-point
//! decimals, and [`Axis`] hides which. Bulk decode is the primitive: [`Axis::decode_into`]
//! resolves the representation once per batch and then runs a monomorphic loop. There is no
//! per-element accessor, because it would move that resolution back inside the row loop.
//!
//! A renderer wants the stored integers rather than coordinates — they are already relative to
//! the file's own offset, so they upload to a vertex buffer without the precision collapse that
//! narrowing a projected `f64` to `f32` would cost. [`Axis::stored`] is that path.

mod batch;
mod error;
mod file;
mod query;

pub use batch::Axis;
pub use batch::Coords;
pub use batch::PointBatch;
pub use batch::Stored;
pub use batch::Transform;
pub use error::Error;
pub use error::Result;
pub use file::Representation;
pub use file::VopcFile;
pub use file::VopcInfo;
pub use query::Bounds;
pub use query::Delivery;
pub use query::Query;

/// The session a VOPC file must be opened with.
///
/// The geometry extension type and its Arrow exporter are registered here. Without the
/// exporter a geometry-representation file cannot cross the Arrow boundary at all — the host
/// resolves an extension-typed column through registered exporters and fails without one.
pub fn session() -> vortex::session::VortexSession {
    use vortex::VortexSessionDefault as _;
    use vortex::io::session::RuntimeSessionExt as _;

    let session = vortex::session::VortexSession::default().with_tokio();
    vortex_geo::initialize(&session);
    session
}
