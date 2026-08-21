// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

use futures::StreamExt as _;
use futures::stream::BoxStream;
use vortex::session::VortexSession;
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::StructArray;
use vortex::array::expr::Expression;
use vortex::file::OpenOptionsSessionExt as _;
use vortex::file::VortexFile;

use crate::Error;
use crate::PointBatch;
use crate::Query;
use crate::Result;
use crate::batch::Transform;

/// The key a conforming file carries its index declaration under.
pub const DECLARATION_KEY: &str = "io.geovortex.index";

/// The key the benchmark corpus carries a position transform under.
///
/// Predates the declaration and is read only by [`VopcFile::open_undeclared`].
const LEGACY_TRANSFORM_KEY: &str = "io.geovortex.position.transform";

/// How a file stores position.
///
/// Reported, not branched on: every coordinate accessor serves both. A renderer reads this only
/// to know whether [`crate::Axis::stored`] will have anything for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Representation {
    /// The host's geometry extension type over `f64`.
    Geometry,
    /// Per-axis decimals plus a declared offset.
    FixedPoint,
}

/// What a consumer can learn before reading a column.
///
/// All of it comes from the footer, so opening a file touches no column data.
#[derive(Debug, Clone)]
pub struct VopcInfo {
    pub points: u64,
    pub representation: Representation,
    pub crs: Option<String>,
    pub columns: Vec<String>,
}

/// A VOPC file, open.
pub struct VopcFile {
    file: VortexFile,
    session: VortexSession,
    info: VopcInfo,
    transforms: Option<[Transform; 3]>,
}

impl VopcFile {
    /// Open a conforming file.
    ///
    /// # Errors
    /// [`Error::NoDeclaration`] where the file carries no index declaration. A reader may not
    /// treat such a file as conforming, so this refuses rather than guessing; see
    /// [`VopcFile::open_undeclared`].
    pub async fn open(path: impl AsRef<std::path::Path>, session: &VortexSession) -> Result<Self> {
        let file = session
            .open_options()
            .include_metadata()
            .open_path(path.as_ref())
            .await?;
        if file.metadata_segment(DECLARATION_KEY).is_none() {
            return Err(Error::NoDeclaration);
        }
        Self::from_open(file, session.clone())
    }

    /// Open a file that predates the index declaration, deriving what can be derived.
    ///
    /// Named so it cannot be mistaken for [`VopcFile::open`]. The benchmark corpus was written
    /// before the declaration existed, so this exists to read it — the representation comes from
    /// the position column's own dtype and the transform from the legacy metadata segment. A
    /// file opened this way is not being treated as conforming; it is being read anyway,
    /// deliberately.
    ///
    /// # Errors
    /// Propagates a failure to open, or a position column this cannot recognise.
    pub async fn open_undeclared(
        path: impl AsRef<std::path::Path>,
        session: &VortexSession,
    ) -> Result<Self> {
        let file = session
            .open_options()
            .include_metadata()
            .open_path(path.as_ref())
            .await?;
        Self::from_open(file, session.clone())
    }

    fn from_open(file: VortexFile, session: VortexSession) -> Result<Self> {
        let dtype = file.dtype().clone();
        let fields = dtype
            .as_struct_fields_opt()
            .ok_or_else(|| Error::UnknownRepresentation("file root is not a struct".into()))?;
        let columns: Vec<String> = fields.names().iter().map(|n| n.to_string()).collect();
        let position = fields
            .field("position")
            .ok_or(Error::NoColumn("position"))?;

        let representation = if position.is_extension() {
            Representation::Geometry
        } else {
            Representation::FixedPoint
        };

        let transforms = match representation {
            Representation::Geometry => None,
            Representation::FixedPoint => {
                let bytes = file
                    .metadata_segment(LEGACY_TRANSFORM_KEY)
                    .ok_or(Error::NoOffset)?;
                Some(decode_transform(bytes.as_ref())?)
            }
        };

        Ok(Self {
            info: VopcInfo {
                points: file.row_count(),
                representation,
                crs: None,
                columns,
            },
            file,
            session,
            transforms,
        })
    }

    /// What this file says about itself. Read from the footer; no column is touched.
    #[must_use]
    pub fn info(&self) -> &VopcInfo {
        &self.info
    }

    /// `level <= k`, as an expression, for a consumer composing its own.
    #[must_use]
    pub fn level_at_most(&self, k: u8) -> Expression {
        use vortex::array::expr as e;
        e::lt_eq(e::get_item("level", e::root()), e::lit(k))
    }

    /// The order this file will actually deliver `query` in.
    ///
    /// Always [`Delivery::Ordered`] today: the host's scan yields row ranges in order, and this
    /// reader has no unordered path, so a query asking for unordered is served ordered. Ordered
    /// satisfies an unordered request, so that is conformant — but a consumer must be able to
    /// find out rather than assume, which is why this exists rather than `Query::delivery`
    /// answering for the file.
    #[must_use]
    pub fn delivery_in_force(&self, _query: &Query) -> crate::Delivery {
        crate::Delivery::Ordered
    }

    /// The batches a query selects.
    ///
    /// Delivery is in ascending file row order unless the query asked otherwise, which under
    /// this profile's ordering means every row of a level arrives before any row of the next.
    /// A consumer may act on a coarse prefix without reading the rest.
    ///
    /// # Errors
    /// Propagates a scan failure, or bounds stating a reference system that is not the file's.
    pub fn batches(&self, query: &Query) -> Result<BoxStream<'static, Result<PointBatch>>> {
        if let Some(bounds) = &query.bounds {
            // Identity, not equivalence. See `Error::CrsMismatch`.
            if let Some(stated) = bounds.crs()
                && Some(stated) != self.info.crs.as_deref()
            {
                return Err(Error::CrsMismatch {
                    bounds: Some(stated.to_owned()),
                    file: self.info.crs.clone(),
                });
            }
        }

        let mut scan = self.file.scan()?;
        if let Some(filter) = self.filter(query) {
            scan = scan.with_filter(filter);
        }

        let session = self.session.clone();
        let transforms = self.transforms;
        let stream = scan.into_array_stream()?.map(move |chunk| {
            let mut ctx = session.create_execution_ctx();
            let array = chunk?;
            let structs = array.execute::<StructArray>(&mut ctx)?;
            PointBatch::new(structs, transforms, &mut ctx)
        });
        Ok(stream.boxed())
    }

    /// The predicate a query pushes down, if any.
    fn filter(&self, query: &Query) -> Option<Expression> {
        use vortex::array::expr as e;
        let mut parts: Vec<Expression> = Vec::new();
        if let Some(k) = query.max_level {
            parts.push(self.level_at_most(k));
        }
        if let Some(bounds) = &query.bounds {
            for (i, name) in ["x", "y"].iter().enumerate() {
                let axis = self.stored_axis(name);
                let (lo, hi) = self.to_stored(i, bounds.min()[i], bounds.max()[i]);
                parts.push(e::and(
                    e::gt_eq(axis.clone(), lo),
                    e::lt_eq(axis, hi),
                ));
            }
        }
        parts.into_iter().reduce(e::and)
    }

    /// The path to one stored axis, which differs by representation.
    fn stored_axis(&self, name: &str) -> Expression {
        use vortex::array::expr as e;
        let position = e::get_item("position", e::root());
        match self.info.representation {
            Representation::Geometry => e::get_item(name, e::ext_storage(position)),
            Representation::FixedPoint => e::get_item(name, position),
        }
    }

    /// A bound in coordinates, translated into whatever the column stores.
    ///
    /// Widened by one stored unit under a fixed-point representation, because the translation is
    /// computed in floating point and a bound that rounded inward would drop qualifying points.
    /// Rounding outward can only admit points an exact recheck removes.
    fn to_stored(&self, axis: usize, lo: f64, hi: f64) -> (Expression, Expression) {
        use vortex::array::expr as e;
        match self.transforms {
            None => (e::lit(lo), e::lit(hi)),
            Some(t) => {
                let Transform { scale, offset } = t[axis];
                let l = ((lo - offset) / scale).floor() - 1.0;
                let h = ((hi - offset) / scale).ceil() + 1.0;
                let clamp = |v: f64| v.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
                (e::lit(clamp(l)), e::lit(clamp(h)))
            }
        }
    }
}

/// Three `(scale, offset)` pairs, little-endian, as the legacy segment carries them.
fn decode_transform(bytes: &[u8]) -> Result<[Transform; 3]> {
    if bytes.len() != 48 {
        return Err(Error::UnknownRepresentation(format!(
            "transform segment is {} bytes, want 48",
            bytes.len()
        )));
    }
    let f = |o: usize| f64::from_le_bytes(bytes[o..o + 8].try_into().expect("8 bytes"));
    Ok([
        Transform { scale: f(0), offset: f(8) },
        Transform { scale: f(16), offset: f(24) },
        Transform { scale: f(32), offset: f(40) },
    ])
}
