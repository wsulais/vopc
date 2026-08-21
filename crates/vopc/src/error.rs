// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

/// What can go wrong reading a VOPC file.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("vortex: {0}")]
    Vortex(#[from] vortex::error::VortexError),

    /// The file has no `io.geovortex.index` segment, so it is not a conforming file.
    ///
    /// A reader may not treat one as conforming, so this is an error rather than a default.
    /// [`crate::VopcFile::open_undeclared`] is the deliberate opt-out.
    #[error("no io.geovortex.index declaration; not a conforming VOPC file")]
    NoDeclaration,

    /// A query's bounds state a coordinate reference system that is not the file's.
    ///
    /// Compared by identity. Two identifiers may denote the same system and this crate does not
    /// decide that — pass bounds built with `Bounds::in_file_crs` to assert it yourself.
    #[error("bounds are in {bounds:?}, file is in {file:?}; if these are the same system, use Bounds::in_file_crs")]
    CrsMismatch {
        bounds: Option<String>,
        file: Option<String>,
    },

    /// A column the query needs is absent from the file or from the batch.
    #[error("no {0} column")]
    NoColumn(&'static str),

    /// The position column is neither a geometry nor a struct of decimals.
    #[error("position column is {0}, which is not a coordinate representation this reads")]
    UnknownRepresentation(String),

    /// A decimal position column with no offset to interpret it by.
    #[error("position is fixed-point but no per-axis offset was declared")]
    NoOffset,
}

pub type Result<T> = std::result::Result<T, Error>;
