pub mod analytics;
pub mod catalog_full;
pub mod collations_tz;
pub mod comprehensive_tsql_part1;
pub mod comprehensive_tsql_part2;
pub mod comprehensive_tsql_part3;
pub mod cte_dml;
pub mod datetime;
pub mod ddl_objects;
pub mod error_parity;
pub mod joins_sets;
pub mod json_xml;
pub mod logic_nulls;
pub mod metadata;
pub mod numeric;
pub mod procedural;
pub mod programmable;
pub mod security_rbac_ddm_rls;
pub mod spatial_broker_fts;
pub mod sql2022_features;
pub mod sql2025_features;
pub mod sqllogic_deep;
pub mod strings;
pub mod temporal_xml_spatial;
pub mod text_conversion;
pub mod tooling_introspection;
pub mod xml_types;

pub struct Scenario {
    pub name: &'static str,
    pub setup: &'static str,
    pub query: &'static str,
    pub expected_rows: Vec<Vec<&'static str>>,
}

pub fn min_compat(name: &str) -> i32 {
    if name.starts_with("sql2025_") {
        170
    } else if name.starts_with("sql2022_")
        || name.starts_with("p2_compat_2022_")
        || name.starts_with("p3_compat_2022_")
        || matches!(
            name,
            "string_split_with_ordinal" | "datetime_eomonth_offset_and_datetrunc"
        )
    {
        160
    } else if matches!(
        name,
        "err_parity_string_truncation_2019_plus" | "p2_err_truncation_2628"
    ) {
        150
    } else {
        130
    }
}

pub fn max_compat(name: &str) -> i32 {
    if name == "err_parity_string_truncation_legacy_2017" {
        140
    } else {
        170
    }
}

pub fn corpus_scenarios(profile: pockettsql_types::SqlServerVersion) -> Vec<Scenario> {
    let mut out = Vec::new();
    out.extend(logic_nulls::scenarios());
    out.extend(numeric::scenarios());
    out.extend(strings::scenarios());
    out.extend(text_conversion::scenarios());
    out.extend(datetime::scenarios());
    out.extend(joins_sets::scenarios());
    out.extend(analytics::scenarios());
    out.extend(cte_dml::scenarios());
    out.extend(json_xml::scenarios());
    out.extend(ddl_objects::scenarios());
    out.extend(procedural::scenarios());
    out.extend(metadata::scenarios());
    out.extend(catalog_full::scenarios());
    out.extend(programmable::scenarios());
    out.extend(xml_types::scenarios());
    out.extend(spatial_broker_fts::scenarios());
    out.extend(collations_tz::scenarios());
    out.extend(temporal_xml_spatial::scenarios(profile));
    out.extend(security_rbac_ddm_rls::scenarios());
    out.extend(tooling_introspection::scenarios(profile));
    out.extend(sqllogic_deep::scenarios());
    out.extend(sql2022_features::scenarios());
    out.extend(sql2025_features::scenarios());
    out.extend(error_parity::scenarios());
    out.extend(comprehensive_tsql_part1::scenarios());
    out.extend(comprehensive_tsql_part2::scenarios());
    out.extend(comprehensive_tsql_part3::scenarios());
    out
}
