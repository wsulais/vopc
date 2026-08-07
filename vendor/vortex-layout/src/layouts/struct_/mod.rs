// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

mod reader;
pub mod writer;

use std::sync::Arc;

use reader::StructReader;
use vortex_array::EmptyMetadata;
use vortex_array::dtype::DType;
use vortex_array::dtype::Field;
use vortex_array::dtype::FieldMask;
use vortex_array::dtype::Nullability;
use vortex_array::dtype::StructFields;
use vortex_error::VortexExpect;
use vortex_error::VortexResult;
use vortex_error::vortex_bail;
use vortex_error::vortex_ensure;
use vortex_error::vortex_err;
use vortex_session::SessionExt;
use vortex_session::VortexSession;
use vortex_session::registry::CachedId;
pub use writer::StructStrategy;

use crate::Layout;
use crate::LayoutChildType;
use crate::LayoutDeserializeArgs;
use crate::LayoutId;
use crate::LayoutParts;
use crate::LayoutReaderContext;
use crate::LayoutReaderRef;
use crate::LayoutRef;
use crate::VTable;
use crate::children::OwnedLayoutChildren;
use crate::segments::SegmentSource;

/// The struct fields a layout should decompose `dtype` into, seeing through an extension
/// type whose storage is a struct.
///
/// GEOVORTEX PATCH (extension-struct shredding). Upstream 0.83.0 matched `DType::Struct`
/// only, so an extension column — `vortex.geo.point`, whose storage is
/// `Struct<x, y, z>` — was written as one opaque leaf and could not be projected per
/// field. Resolving through the storage dtype here lets the struct layout carry an
/// extension dtype while decomposing its storage, so the column still reads back as its
/// extension type.
pub fn shreddable_struct_fields(dtype: &DType) -> Option<&StructFields> {
    match dtype {
        DType::Extension(ext) => ext.storage_dtype().as_struct_fields_opt(),
        other => other.as_struct_fields_opt(),
    }
}

/// Whether the writer shreds extension-over-struct columns, read once from
/// `VORTEX_SHRED_EXTENSIONS` (default on; set to `0` to write upstream 0.83.0 layouts).
///
/// The switch exists so both layouts can be measured from one binary in one cache state.
/// Comparing a patched build against a remembered number from an earlier build compares
/// the machine as much as the patch. It affects the *writer* only: the reader decides per
/// file, from the layout it finds, so files written either way keep reading.
pub fn extension_shredding_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("VORTEX_SHRED_EXTENSIONS").map(|v| v != "0").unwrap_or(true)
    })
}

/// The dtype a struct layout's children are drawn from: `dtype` itself, or the storage
/// dtype when `dtype` is an extension over a struct.
pub fn shreddable_storage_dtype(dtype: &DType) -> &DType {
    match dtype {
        DType::Extension(ext) if ext.storage_dtype().is_struct() => ext.storage_dtype(),
        other => other,
    }
}

/// Struct layout vtable.
#[derive(Clone, Debug)]
pub struct Struct;

/// Backwards-compatible name for the struct layout plugin.
pub use Struct as StructLayoutEncoding;

/// A layout decomposing a struct into one child per field and optional validity.
pub type StructLayout = Layout<Struct>;

impl VTable for Struct {
    type LayoutData = ();
    type Metadata = EmptyMetadata;

    fn id(&self) -> LayoutId {
        static ID: CachedId = CachedId::new("vortex.struct");
        *ID
    }

    fn metadata(_layout: &Layout<Self>) -> Self::Metadata {
        EmptyMetadata
    }

    fn deserialize(
        &self,
        args: &LayoutDeserializeArgs<'_>,
        _metadata: &EmptyMetadata,
    ) -> VortexResult<Self::LayoutData> {
        Layout::<Struct>::validate_children(args.dtype, args.children.nchildren())?;

        for idx in 0..args.children.nchildren() {
            let child_row_count = args.children.child_row_count(idx);
            vortex_ensure!(
                child_row_count == args.row_count,
                "Struct child {idx} row count does not match parent"
            );
        }
        Ok(())
    }

    fn child_dtype(layout: &Layout<Self>, index: usize) -> VortexResult<DType> {
        StructLayout::child_dtype(layout.dtype(), index)
    }

    fn child_type(layout: &Layout<Self>, idx: usize) -> LayoutChildType {
        let schema_index = if layout.dtype().is_nullable() {
            idx.saturating_sub(1)
        } else {
            idx
        };
        if idx == 0 && layout.dtype().is_nullable() {
            LayoutChildType::Auxiliary("validity".into())
        } else {
            LayoutChildType::Field(
                layout
                    .struct_fields()
                    .field_name(schema_index)
                    .vortex_expect("Field index out of bounds")
                    .clone(),
            )
        }
    }

    fn new_reader(
        layout: &Layout<Self>,
        name: Arc<str>,
        segment_source: Arc<dyn SegmentSource>,
        session: &VortexSession,
        ctx: &LayoutReaderContext,
    ) -> VortexResult<LayoutReaderRef> {
        Ok(Arc::new(StructReader::try_new(
            layout.clone(),
            name,
            segment_source,
            session.session(),
            ctx.clone(),
        )?))
    }
}

impl Layout<Struct> {
    /// Construct a struct layout from owned children.
    pub fn new(row_count: u64, dtype: DType, children: Vec<LayoutRef>) -> Self {
        Self::validate_children(&dtype, children.len()).vortex_expect("invalid struct children");
        LayoutParts::new(
            Struct,
            dtype,
            row_count,
            Vec::new(),
            OwnedLayoutChildren::layout_children(children),
            (),
        )
        .into_typed()
    }

    /// Returns the struct fields, seeing through an extension over a struct.
    pub fn struct_fields(&self) -> &StructFields {
        shreddable_struct_fields(self.dtype())
            .vortex_expect("Struct layout dtype must be a struct, or an extension over one")
    }

    /// Invokes `per_child` for fields selected by `field_mask`.
    pub fn matching_fields<F>(&self, field_mask: &[FieldMask], mut per_child: F) -> VortexResult<()>
    where
        F: FnMut(FieldMask, usize) -> VortexResult<()>,
    {
        if field_mask.iter().any(|mask| mask.matches_all()) {
            for idx in 0..self.struct_fields().nfields() {
                per_child(FieldMask::All, idx)?;
            }
            return Ok(());
        }

        for path in field_mask {
            let Some(field) = path.starting_field()? else {
                continue;
            };
            let Field::Name(field_name) = field else {
                vortex_bail!("Expected field name, got {field:?}");
            };
            let idx = self
                .struct_fields()
                .find(field_name)
                .ok_or_else(|| vortex_err!("Field not found: {field_name}"))?;
            per_child(path.clone().step_into()?, idx)?;
        }
        Ok(())
    }

    fn validate_children(dtype: &DType, nchildren: usize) -> VortexResult<()> {
        let fields = shreddable_struct_fields(dtype)
            .ok_or_else(|| vortex_err!("Expected struct dtype, or an extension over one"))?;
        let expected = fields.nfields() + usize::from(dtype.is_nullable());
        vortex_ensure!(
            nchildren == expected,
            "Struct layout has {nchildren} children, expected {expected}"
        );
        Ok(())
    }

    fn child_dtype(dtype: &DType, index: usize) -> VortexResult<DType> {
        let schema_index = if dtype.is_nullable() {
            index.saturating_sub(1)
        } else {
            index
        };
        if index == 0 && dtype.is_nullable() {
            Ok(DType::Bool(Nullability::NonNullable))
        } else {
            shreddable_struct_fields(dtype)
                .and_then(|fields| fields.field_by_index(schema_index))
                .ok_or_else(|| vortex_err!("Missing field {schema_index}"))
        }
    }
}
