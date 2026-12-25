//! The flags of a value: whether it is valid, and larger than a hemisphere.
use super::{topology, Fault, Spatial};

pub(super) fn set_flags(value: &mut Spatial) -> Result<(), Fault> {
    if value.shape.kind == super::Kind::FullGlobe {
        value.large = true;
        return Ok(());
    }
    if value.geography && topology::has_opposite_ends(value) {
        return Err(Fault {
            exception: "Microsoft.SqlServer.Types.GLArgumentException",
            ..Fault::new("24206: The specified input cannot be accepted because it contains an edge with antipodal points. For information about using spatial methods with FullGlobe objects, see Types of Spatial Data in SQL Server Books Online.",
                &["GLNativeMethods.ThrowExceptionForHr(GL_HResult errorCode)", "GLNativeMethods.GeodeticIsValid(GeoData& g, Double eccentricity, Boolean forceKatmai)",
                    "SqlGeography.IsValidExpensive(Boolean forceKatmai)"])
        });
    }
    value.valid = topology::problem(value).is_none();
    value.large = value.valid && value.geography && value.shape.dimension() == 2 && topology::is_large(value);
    Ok(())
}
