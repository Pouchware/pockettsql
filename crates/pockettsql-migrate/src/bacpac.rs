use crate::verification::{build_select_projection, mismatch};
use crate::ddl_emit::qualified_name;
use crate::loader::first_rs;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;

use pockettsql_tds::{OffsetBasis, decode_temporal_payload};
#[cfg(test)]
use pockettsql_engine::Engine;
use pockettsql_types::{SqlDecimal, SqlError, SqlType, SqlValue};
use roxmltree::Node;
use zip::ZipArchive;

use crate::loader::{
    finalize_target_database, load_table_rows_batch,
    query_target_table_count, validate_dry_run,
};
use crate::model::{
    CheckConstraintDef, ColumnDef, DatabaseMigrationResult, ForeignKeyDef, IndexColumnDef,
    IndexDef, MigratedDatabase, MigrationReport, MigrationWarning, ModuleDef, ModuleKind,
    PrimaryKeyDef, SequenceDef, SynonymDef, TableDef, TableMigrationSummary, TableTypeDef,
    UniqueConstraintDef, VerifyTableResult,
};

#[derive(Debug, Clone)]
pub struct BacpacMigrateOptions {
    pub input_path: std::path::PathBuf,
    pub database: Option<String>,
    pub data_dir: std::path::PathBuf,
    pub replace: bool,
    pub dry_run: bool,
    pub verify: bool,
    pub batch_size: usize,
    pub strict_modules: bool,
}

fn read_member(
    archive: &mut ZipArchive<File>,
    index: usize,
    columns: &[&ColumnDef],
) -> Result<Vec<Vec<SqlValue>>, SqlError> {
    let mut member = archive.by_index(index)
        .map_err(|e| SqlError::internal(format!("Failed opening BCP member {index}: {e}")))?;
    let mut raw = Vec::new();
    member.read_to_end(&mut raw)
        .map_err(|e| SqlError::internal(format!("Failed reading BCP member {index}: {e}")))?;
    decode_bcp_rows(&raw, columns)
}

pub fn migrate_bacpac(opts: &BacpacMigrateOptions) -> Result<MigrationReport, SqlError> {
    let f = File::open(&opts.input_path).map_err(|e| {
        SqlError::internal(format!(
            "Failed opening BACPAC '{}': {e}",
            opts.input_path.display()
        ))
    })?;
    let mut archive = ZipArchive::new(f)
        .map_err(|e| SqlError::internal(format!("Invalid BACPAC ZIP archive: {e}")))?;

    let model_xml = {
        let mut mf = archive
            .by_name("model.xml")
            .map_err(|e| SqlError::internal(format!("Missing model.xml in BACPAC: {e}")))?;
        let mut s = String::new();
        mf.read_to_string(&mut s)
            .map_err(|e| SqlError::internal(format!("Failed reading model.xml: {e}")))?;
        s
    };

    let db_name = opts
        .database
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            opts.input_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("MigratedDb")
                .to_string()
        });

    let migrated = parse_bacpac_model(&db_name, &model_xml)?;
    crate::loader::foreign_key_order(&migrated)?;

    let mut bcp_map = HashMap::new();
    for t in &migrated.tables {
        bcp_map.insert(format!("{}.{}", t.schema, t.name).to_ascii_lowercase(), Vec::new());
    }
    let mut models = 0;
    for i in 0..archive.len() {
        let entry = archive.by_index(i)
            .map_err(|e| SqlError::internal(format!("Failed scanning ZIP index {i}: {e}")))?;
        let name = entry.name()
            .map_err(|e| SqlError::internal(format!("Invalid ZIP entry {i}: {e}")))?;
        let path = name.to_ascii_lowercase();
        if path == "model.xml" {
            models += 1;
        }
        if !path.ends_with(".bcp") {
            continue;
        }
        let (dir, _) = path.strip_prefix("data/")
            .and_then(|p| p.split_once('/'))
            .filter(|(_, file)| !file.contains('/'))
            .ok_or_else(|| SqlError::internal(format!("Unsupported BCP path '{name}'.")))?;
        let files = bcp_map.get_mut(dir)
            .ok_or_else(|| SqlError::internal(format!("Unmapped BCP member '{name}'.")))?;
        files.push((path, i));
    }
    if models != 1 {
        return Err(SqlError::internal("Ambiguous BACPAC model.xml."));
    }
    for files in bcp_map.values_mut() {
        files.sort_unstable();
        if files.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(SqlError::internal("Duplicate BCP member path."));
        }
    }
    // Validate input before --replace can drop a database. Re-read each
    // member on import rather than retaining the entire archive in memory.
    if opts.dry_run || opts.replace {
        for t in &migrated.tables {
            let key = format!("{}.{}", t.schema, t.name).to_ascii_lowercase();
            let cols: Vec<_> = t.columns.iter().filter(|c| c.is_loadable()).collect();
            for (_, index) in &bcp_map[&key] {
                for row in read_member(&mut archive, *index, &cols)? {
                    for (value, col) in row.iter().zip(&cols) {
                        crate::ddl_emit::format_sql_literal(value, col)?;
                    }
                }
            }
        }
    }

    if opts.dry_run {
        return Ok(MigrationReport {
            mode: "bacpac".to_string(),
            dry_run: true,
            databases: vec![validate_dry_run(&migrated)],
        });
    }

    let inst = pockettsql_catalog::Instance::open_dir(&opts.data_dir)?;
    let (import, mut sess) = crate::staging::Import::begin(&opts.data_dir, &inst, &migrated, opts.replace)?;

    let mut table_max_ids = Vec::with_capacity(migrated.tables.len());
    let mut table_summaries = Vec::with_capacity(migrated.tables.len());
    let batch_sz = opts.batch_size.max(1);

    for t in &migrated.tables {
        let key = format!("{}.{}", t.schema, t.name).to_ascii_lowercase();
        let bcp_files = &bcp_map[&key];
        let loadable: Vec<&ColumnDef> = t.columns.iter().filter(|c| c.is_loadable()).collect();
        let mut total_rows = 0usize;
        let mut max_id: Option<i64> = None;

        // Archive members need not follow key order. Retain decoded rows
        // only for explicit verification and compare the entire multiset.
        let mut expected = Vec::new();
        for (_, index) in bcp_files {
            let decoded = read_member(&mut archive, *index, &loadable)?;
            total_rows += decoded.len();
            for chunk in decoded.chunks(batch_sz) {
                load_table_rows_batch(&mut sess, t, &loadable, chunk, &mut max_id)?;
            }
            if opts.verify {
                expected.extend(decoded);
            }
        }

        table_max_ids.push(max_id);
        let verification = if opts.verify {
            let tgt_cnt = query_target_table_count(&mut sess, &t.schema, &t.name)?;
            let sample_mismatch = if tgt_cnt != total_rows {
                Some(format!("source={total_rows} target={tgt_cnt}"))
            } else if total_rows == 0 {
                None
            } else {
                let sql = format!("SELECT {} FROM {};",
                    build_select_projection(&loadable), qualified_name(&t.schema, &t.name));
                let outputs = sess.execute_batch(&sql)?;
                let target = first_rs(&outputs)
                    .ok_or_else(|| SqlError::internal("Missing BCP verification result set."))?;
                let types: Vec<_> = loadable.iter().map(|c| c.type_name.to_ascii_lowercase()).collect();
                mismatch(&types, &expected, &target.rows, false)?
                    .map(|i| format!("BCP value or multiplicity mismatch at target row {}", i+1))
            };
            Some(VerifyTableResult {
                source_rows: total_rows,
                target_rows: tgt_cnt,
                rows_matched: sample_mismatch.is_none(),
                sample_mismatch,
            })
        } else {
            None
        };
        table_summaries.push(TableMigrationSummary {
            schema: t.schema.clone(),
            name: t.name.clone(),
            rows_loaded: total_rows,
            verification,
        });
    }

    let mut warnings = migrated.warnings.clone();
    let modules_applied = finalize_target_database(
        &mut sess,
        &migrated,
        &table_max_ids,
        &mut warnings,
        opts.strict_modules,
    )?;

    import.publish(&inst, sess, &table_summaries)?;
    Ok(MigrationReport {
        mode: "bacpac".to_string(),
        dry_run: false,
        databases: vec![DatabaseMigrationResult {
            database: migrated.name,
            tables: table_summaries,
            modules_applied,
            warnings,
        }],
    })
}

fn split_dac_parts(name: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_bracket = false;
    let chars: Vec<char> = name.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_bracket {
            if ch == ']' {
                if i + 1 < chars.len() && chars[i + 1] == ']' {
                    cur.push(']');
                    i += 2;
                    continue;
                }
                in_bracket = false;
            } else {
                cur.push(ch);
            }
        } else if ch == '[' {
            in_bracket = true;
        } else if ch == '.' {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
        i += 1;
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

fn child_prop<'a>(node: Node<'a, 'a>, prop_name: &str) -> Option<String> {
    for ch in node.children().filter(|n| n.is_element()) {
        if ch.tag_name().name() == "Property" && ch.attribute("Name") == Some(prop_name) {
            if let Some(v) = ch.attribute("Value") {
                return Some(v.to_string());
            }
            for sub in ch.children().filter(|n| n.is_element()) {
                if sub.tag_name().name() == "Value" {
                    return Some(sub.text().unwrap_or_default().to_string());
                }
            }
        }
    }
    None
}

fn child_rel<'a>(node: Node<'a, 'a>, rel_name: &str) -> Option<Node<'a, 'a>> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == "Relationship" && n.attribute("Name") == Some(rel_name))
}

fn rel_first_ref(node: Node<'_, '_>, rel_name: &str) -> Option<String> {
    let rel = child_rel(node, rel_name)?;
    for entry in rel.children().filter(|n| n.is_element() && n.tag_name().name() == "Entry") {
        if let Some(r) = entry
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "References")
        {
            return r.attribute("Name").map(ToString::to_string);
        }
    }
    None
}

fn rel_all_refs(node: Node<'_, '_>, rel_name: &str) -> Vec<String> {
    let Some(rel) = child_rel(node, rel_name) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rel.children().filter(|n| n.is_element() && n.tag_name().name() == "Entry") {
        if let Some(r) = entry
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "References")
            && let Some(name) = r.attribute("Name")
        {
            out.push(name.to_string());
        }
    }
    out
}

fn annotation_prop<'a>(node: Node<'a, 'a>, ann_type: &str, prop_name: &str) -> Option<String> {
    for ch in node.children().filter(|n| n.is_element()) {
        if ch.tag_name().name() == "Annotation" && ch.attribute("Type") == Some(ann_type) {
            if prop_name == "@Name" {
                return ch.attribute("Name").map(ToString::to_string);
            }
            if let Some(v) = child_prop(ch, prop_name) {
                return Some(v);
            }
        }
    }
    None
}

fn annotation_by_type_name<'a>(
    node: Node<'a, 'a>,
    ann_type: &str,
    ann_name: &str,
    prop_name: &str,
) -> Option<String> {
    for ch in node.children().filter(|n| n.is_element()) {
        if ch.tag_name().name() == "Annotation"
            && ch.attribute("Type") == Some(ann_type)
            && ch.attribute("Name") == Some(ann_name)
        {
            return child_prop(ch, prop_name);
        }
    }
    None
}

fn parse_column_from_element(col_el: Node<'_, '_>, col_name: String) -> Result<ColumnDef, SqlError> {
    let elem_type = col_el.attribute("Type").unwrap_or("");
    if elem_type == "SqlComputedColumn" {
        let def = child_prop(col_el, "ExpressionScript");
        let is_persisted = child_prop(col_el, "IsPersisted")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        return Ok(ColumnDef {
            name: col_name,
            type_name: "int".to_string(),
            max_length: 0,
            precision: 0,
            scale: 0,
            is_max: false,
            nullable: true,
            is_identity: false,
            identity_seed: 1,
            identity_increment: 1,
            identity_last_value: None,
            is_computed: true,
            computed_definition: def,
            is_persisted,
            default_definition: None,
            default_name: None,
            collation_name: None,
            masking_function: None,
        });
    }

    let nullable = child_prop(col_el, "IsNullable")
        .map(|v| !v.eq_ignore_ascii_case("false"))
        .unwrap_or(true);
    let is_identity = child_prop(col_el, "IsIdentity")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let identity_seed = child_prop(col_el, "IdentitySeed")
        .map(|s| s.parse::<i64>().map_err(|_| SqlError::internal("Invalid BACPAC identity value."))).transpose()?
        .unwrap_or(1);
    let identity_increment = child_prop(col_el, "IdentityIncrement")
        .map(|s| s.parse::<i64>().map_err(|_| SqlError::internal("Invalid BACPAC identity value."))).transpose()?
        .unwrap_or(1);
    let identity_last_value =
        annotation_by_type_name(col_el, "OnlinePropertyAnnotation", "[LastValue]", "Value")
            .map(|s| s.parse::<i64>().map_err(|_| SqlError::internal("Invalid BACPAC identity value."))).transpose()?;
    let collation_name = child_prop(col_el, "Collation");
    let masking_function = child_prop(col_el, "MaskingFunction");

    let mut type_name = "nvarchar".to_string();
    let mut max_length = 0i32;
    let mut precision = 18u8;
    let mut scale = 0u8;
    let mut is_max = false;

    if let Some(ts_rel) = child_rel(col_el, "TypeSpecifier")
        && let Some(entry) = ts_rel
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "Entry")
        && let Some(spec) = entry.children().find(|n| n.is_element())
    {
        if let Some(tref) = rel_first_ref(spec, "Type") {
            let parts = split_dac_parts(&tref);
            if let Some(last) = parts.last() {
                type_name = last.to_ascii_lowercase();
            }
        }
        is_max = child_prop(spec, "IsMax").is_some_and(|v| v.eq_ignore_ascii_case("true"));
        if let Some(len_s) = child_prop(spec, "Length")
            && let Ok(l) = len_s.parse::<i32>()
        {
            max_length = l;
        }
        if let Some(p_s) = child_prop(spec, "Precision")
            && let Ok(p) = p_s.parse::<u8>()
        {
            precision = p;
        }
        if let Some(sc_s) = child_prop(spec, "Scale")
            && let Ok(sc) = sc_s.parse::<u8>()
        {
            scale = sc;
        } else if matches!(type_name.as_str(), "time" | "datetime2" | "datetimeoffset") {
            scale = 7;
        }
        if spec.attribute("Type") == Some("SqlXmlTypeSpecifier") {
            type_name = "xml".to_string();
        }
    }

    if matches!(
        type_name.as_str(),
        "char" | "varchar" | "nchar" | "nvarchar" | "binary" | "varbinary"
    ) && !is_max
        && max_length == 0
    {
        max_length = 1;
    }

    Ok(ColumnDef {
        name: col_name,
        type_name,
        max_length,
        precision,
        scale,
        is_max,
        nullable,
        is_identity,
        identity_seed,
        identity_increment,
        identity_last_value,
        is_computed: false,
        computed_definition: None,
        is_persisted: false,
        default_definition: None,
        default_name: None,
        collation_name,
        masking_function,
    })
}

fn parse_indexed_columns(node: Node<'_, '_>) -> Vec<IndexColumnDef> {
    let Some(rel) = child_rel(node, "ColumnSpecifications") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rel.children().filter(|n| n.is_element() && n.tag_name().name() == "Entry") {
        for spec in entry.children().filter(|n| n.is_element()) {
            if let Some(cref) = rel_first_ref(spec, "Column") {
                let parts = split_dac_parts(&cref);
                if let Some(col_name) = parts.last() {
                    let descending = child_prop(spec, "IsAscending")
                        .is_some_and(|v| v.eq_ignore_ascii_case("false"));
                    out.push(IndexColumnDef {
                        name: col_name.clone(),
                        descending,
                    });
                }
            }
        }
    }
    out
}

fn parse_inline_or_elem_name(node: Node<'_, '_>, fallback: &str) -> String {
    if let Some(n) = node.attribute("Name") {
        let parts = split_dac_parts(n);
        if let Some(last) = parts.last() {
            return last.clone();
        }
    }
    if let Some(n) = annotation_prop(node, "SqlInlineConstraintAnnotation", "@Name") {
        let parts = split_dac_parts(&n);
        if let Some(last) = parts.last() {
            return last.clone();
        }
    }
    fallback.to_string()
}

pub fn parse_bacpac_model(db_name: &str, model_xml: &str) -> Result<MigratedDatabase, SqlError> {
    let doc = roxmltree::Document::parse(model_xml)
        .map_err(|e| SqlError::internal(format!("Failed parsing model.xml: {e}")))?;

    let root = doc.root_element();
    let dsp = root.attribute("DspName").unwrap_or("Sql160DatabaseSchemaProvider");
    let compatibility_level = if dsp.contains("Sql170") {
        170
    } else if dsp.contains("Sql160") {
        160
    } else if dsp.contains("Sql150") {
        150
    } else if dsp.contains("Sql140") {
        140
    } else if dsp.contains("Sql130") {
        130
    } else if dsp.contains("Sql120") {
        120
    } else if dsp.contains("Sql110") {
        110
    } else {
        160
    };

    let model_node = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "Model")
        .ok_or_else(|| SqlError::internal("Missing <Model> in model.xml"))?;

    let mut collation_name = None;
    let mut schemas = Vec::new();
    let mut table_types = Vec::new();
    let mut sequences = Vec::new();
    let mut synonyms = Vec::new();
    let mut tables: Vec<TableDef> = Vec::new();
    let mut table_idx_by_key: HashMap<String, usize> = HashMap::new();
    let mut modules = Vec::new();
    let mut warnings = Vec::new();

    // First pass: DbOptions, Schemas, TableTypes, Sequences, Synonyms, Tables, Modules
    for el in model_node
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "Element")
    {
        let ty = el.attribute("Type").unwrap_or("");
        match ty {
            "SqlDatabaseOptions" => {
                collation_name = child_prop(el, "Collation");
            }
            "SqlSchema" => {
                if let Some(n) = el.attribute("Name") {
                    let parts = split_dac_parts(n);
                    if let Some(s) = parts.last() {
                        schemas.push(s.clone());
                    }
                }
            }
            "SqlTableType" => {
                if let Some(n) = el.attribute("Name") {
                    let parts = split_dac_parts(n);
                    if parts.len() >= 2 {
                        let schema = parts[0].clone();
                        let name = parts[1].clone();
                        let mut cols = Vec::new();
                        if let Some(crel) = child_rel(el, "Columns") {
                            for entry in crel.children().filter(|n| n.is_element() && n.tag_name().name() == "Entry") {
                                for cel in entry.children().filter(|n| n.is_element()) {
                                    if let Some(cn) = cel.attribute("Name") {
                                        let cparts = split_dac_parts(cn);
                                        if let Some(col_name) = cparts.last() {
                                            cols.push(parse_column_from_element(cel, col_name.clone())?);
                                        }
                                    }
                                }
                            }
                        }
                        table_types.push(TableTypeDef {
                            schema,
                            name,
                            columns: cols,
                        });
                    }
                }
            }
            "SqlSequence" => {
                if let Some(n) = el.attribute("Name") {
                    let parts = split_dac_parts(n);
                    if parts.len() >= 2 {
                        let start_value = child_prop(el, "StartValue")
                            .and_then(|s| s.parse::<i64>().ok())
                            .unwrap_or(1);
                        let increment = child_prop(el, "Increment")
                            .and_then(|s| s.parse::<i64>().ok())
                            .unwrap_or(1);
                        let current_value = annotation_by_type_name(
                            el,
                            "OnlinePropertyAnnotation",
                            "[CurrentValue]",
                            "Value",
                        )
                        .and_then(|s| s.parse::<i64>().ok());
                        let mut type_name = "bigint".to_string();
                        if let Some(trel) = child_rel(el, "TypeSpecifier")
                            && let Some(entry) = trel.children().find(|n| n.is_element() && n.tag_name().name() == "Entry")
                            && let Some(spec) = entry.children().find(|n| n.is_element())
                            && let Some(r) = rel_first_ref(spec, "Type")
                            && let Some(last) = split_dac_parts(&r).last()
                        {
                            type_name = last.to_ascii_lowercase();
                        }
                        sequences.push(SequenceDef {
                            schema: parts[0].clone(),
                            name: parts[1].clone(),
                            type_name,
                            start_value,
                            increment,
                            current_value,
                        });
                    }
                }
            }
            "SqlSynonym" => {
                if let Some(n) = el.attribute("Name") {
                    let parts = split_dac_parts(n);
                    if parts.len() >= 2
                        && let Some(target) = rel_first_ref(el, "ForObject")
                    {
                        synonyms.push(SynonymDef {
                            schema: parts[0].clone(),
                            name: parts[1].clone(),
                            base_object_name: target,
                        });
                    }
                }
            }
            "SqlTable" => {
                if let Some(n) = el.attribute("Name") {
                    let parts = split_dac_parts(n);
                    if parts.len() >= 2 {
                        let schema = parts[0].clone();
                        let name = parts[1].clone();
                        let mut cols = Vec::new();
                        if let Some(crel) = child_rel(el, "Columns") {
                            for entry in crel.children().filter(|n| n.is_element() && n.tag_name().name() == "Entry") {
                                for cel in entry.children().filter(|n| n.is_element()) {
                                    if let Some(cn) = cel.attribute("Name") {
                                        let cparts = split_dac_parts(cn);
                                        if let Some(col_name) = cparts.last() {
                                            cols.push(parse_column_from_element(cel, col_name.clone())?);
                                        }
                                    }
                                }
                            }
                        }
                        let key = format!("{schema}.{name}").to_ascii_lowercase();
                        if table_idx_by_key.insert(key, tables.len()).is_some() {
                            return Err(SqlError::internal("Ambiguous BACPAC schema.table mapping."));
                        }
                        tables.push(TableDef {
                            schema,
                            name,
                            columns: cols,
                            primary_key: None,
                            unique_constraints: Vec::new(),
                            check_constraints: Vec::new(),
                            indexes: Vec::new(),
                            foreign_keys: Vec::new(),
                        });
                    }
                }
            }
            "SqlView" => {
                if let Some(n) = el.attribute("Name") {
                    let parts = split_dac_parts(n);
                    if parts.len() >= 2
                        && let Some(query) = child_prop(el, "QueryScript")
                    {
                        let hdr = annotation_prop(el, "SysCommentsObjectAnnotation", "HeaderContents")
                            .unwrap_or_else(|| format!("CREATE VIEW [{}].[{}] AS", parts[0], parts[1]));
                        let def = format!("{hdr}\n{query};");
                        modules.push(ModuleDef {
                            schema: parts[0].clone(),
                            name: parts[1].clone(),
                            kind: ModuleKind::View,
                            definition: def,
                        });
                    }
                }
            }
            "SqlProcedure" => {
                if let Some(n) = el.attribute("Name") {
                    let parts = split_dac_parts(n);
                    if parts.len() >= 2
                        && let Some(body) = child_prop(el, "BodyScript")
                    {
                        let hdr = annotation_prop(el, "SysCommentsObjectAnnotation", "HeaderContents")
                            .unwrap_or_else(|| format!("CREATE PROCEDURE [{}].[{}] AS", parts[0], parts[1]));
                        modules.push(ModuleDef {
                            schema: parts[0].clone(),
                            name: parts[1].clone(),
                            kind: ModuleKind::Procedure,
                            definition: format!("{hdr}\n{body}"),
                        });
                    }
                }
            }
            "SqlScalarFunction"
            | "SqlInlineTableValuedFunction"
            | "SqlMultiStatementTableValuedFunction" => {
                if let Some(n) = el.attribute("Name") {
                    let parts = split_dac_parts(n);
                    if parts.len() >= 2 {
                        let body_opt = child_prop(el, "BodyScript").or_else(|| {
                            child_rel(el, "FunctionBody").and_then(|rel| {
                                rel.children()
                                    .filter(|n| n.is_element() && n.tag_name().name() == "Entry")
                                    .find_map(|entry| {
                                        entry.children().find(|n| n.is_element()).and_then(|imp| {
                                            let hdr = annotation_prop(
                                                imp,
                                                "SysCommentsObjectAnnotation",
                                                "HeaderContents",
                                            )?;
                                            let b = child_prop(imp, "BodyScript")
                                                .or_else(|| child_prop(imp, "QueryScript"))?;
                                            Some(format!("{hdr}\n{b}"))
                                        })
                                    })
                            })
                        });
                        if let Some(def) = body_opt {
                            let full_def = if def.trim_start().to_ascii_uppercase().starts_with("CREATE") {
                                def
                            } else {
                                let hdr = annotation_prop(el, "SysCommentsObjectAnnotation", "HeaderContents")
                                    .unwrap_or_else(|| format!("CREATE FUNCTION [{}].[{}]() RETURNS INT AS", parts[0], parts[1]));
                                format!("{hdr}\n{def}")
                            };
                            modules.push(ModuleDef {
                                schema: parts[0].clone(),
                                name: parts[1].clone(),
                                kind: ModuleKind::Function,
                                definition: full_def,
                            });
                        }
                    }
                }
            }
            "SqlDmlTrigger" => {
                if let Some(n) = el.attribute("Name") {
                    let parts = split_dac_parts(n);
                    if parts.len() >= 2
                        && let Some(body) = child_prop(el, "BodyScript")
                    {
                        let hdr = annotation_prop(el, "SysCommentsObjectAnnotation", "HeaderContents")
                            .unwrap_or_default();
                        let def = if hdr.is_empty() { body } else { format!("{hdr}\n{body}") };
                        modules.push(ModuleDef {
                            schema: parts[0].clone(),
                            name: parts[1].clone(),
                            kind: ModuleKind::Trigger,
                            definition: def,
                        });
                    }
                }
            }
            "SqlAssembly" => {
                let obj = el.attribute("Name").unwrap_or("Assembly").to_string();
                warnings.push(MigrationWarning {
                    category: "unsupported_clr".to_string(),
                    object_name: obj,
                    message: ".NET CLR assemblies are out of scope in pockettsql and skipped.".to_string(),
                });
            }
            "SqlColumnStoreIndex" => {
                let obj = el.attribute("Name").unwrap_or("ColumnstoreIndex").to_string();
                warnings.push(MigrationWarning {
                    category: "columnstore_index".to_string(),
                    object_name: obj,
                    message: "Clustered/Nonclustered Columnstore index metadata ignored; row B-tree storage is used.".to_string(),
                });
            }
            _ => {}
        }
    }

    // Second pass: attach constraints and indexes onto tables
    for el in model_node
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "Element")
    {
        let ty = el.attribute("Type").unwrap_or("");
        match ty {
            "SqlPrimaryKeyConstraint" => {
                if let Some(tref) = rel_first_ref(el, "DefiningTable") {
                    let tp = split_dac_parts(&tref);
                    if tp.len() >= 2
                        && let Some(&ti) = table_idx_by_key.get(&format!("{}.{}", tp[0], tp[1]).to_ascii_lowercase())
                    {
                        let cols = parse_indexed_columns(el);
                        let name = parse_inline_or_elem_name(el, &format!("PK_{}", tables[ti].name));
                        tables[ti].primary_key = Some(PrimaryKeyDef { name, columns: cols });
                    }
                }
            }
            "SqlUniqueConstraint" => {
                if let Some(tref) = rel_first_ref(el, "DefiningTable") {
                    let tp = split_dac_parts(&tref);
                    if tp.len() >= 2
                        && let Some(&ti) = table_idx_by_key.get(&format!("{}.{}", tp[0], tp[1]).to_ascii_lowercase())
                    {
                        let cols = parse_indexed_columns(el);
                        let idx = tables[ti].unique_constraints.len();
                        let name = parse_inline_or_elem_name(el, &format!("UQ_{}_{idx}", tables[ti].name));
                        tables[ti].unique_constraints.push(UniqueConstraintDef { name, columns: cols });
                    }
                }
            }
            "SqlDefaultConstraint" => {
                if let Some(cref) = rel_first_ref(el, "TargetColumn")
                    && let Some(expr) = child_prop(el, "DefaultExpressionScript")
                {
                    let cp = split_dac_parts(&cref);
                    if cp.len() >= 3
                        && let Some(&ti) = table_idx_by_key.get(&format!("{}.{}", cp[0], cp[1]).to_ascii_lowercase())
                        && let Some(col) = tables[ti]
                            .columns
                            .iter_mut()
                            .find(|c| c.name.eq_ignore_ascii_case(&cp[2]))
                    {
                        col.default_definition = Some(expr);
                        col.default_name = el
                            .attribute("Name")
                            .and_then(|n| split_dac_parts(n).last().cloned());
                    }
                }
            }
            "SqlCheckConstraint" => {
                if let Some(tref) = rel_first_ref(el, "DefiningTable")
                    && let Some(expr) = child_prop(el, "CheckExpressionScript")
                {
                    let tp = split_dac_parts(&tref);
                    if tp.len() >= 2
                        && let Some(&ti) = table_idx_by_key.get(&format!("{}.{}", tp[0], tp[1]).to_ascii_lowercase())
                    {
                        let idx = tables[ti].check_constraints.len();
                        let name = parse_inline_or_elem_name(el, &format!("CK_{}_{idx}", tables[ti].name));
                        tables[ti].check_constraints.push(CheckConstraintDef {
                            name,
                            definition: expr,
                        });
                    }
                }
            }
            "SqlIndex" => {
                if let Some(tref) = rel_first_ref(el, "IndexedObject") {
                    let tp = split_dac_parts(&tref);
                    if tp.len() >= 2
                        && let Some(&ti) = table_idx_by_key.get(&format!("{}.{}", tp[0], tp[1]).to_ascii_lowercase())
                    {
                        let cols = parse_indexed_columns(el);
                        let included_columns: Vec<String> = rel_all_refs(el, "IncludedColumns")
                            .into_iter()
                            .filter_map(|r| split_dac_parts(&r).last().cloned())
                            .collect();
                        let is_unique = child_prop(el, "IsUnique")
                            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
                        let filter_definition = child_prop(el, "FilterPredicate");
                        let name = parse_inline_or_elem_name(el, "IX_Idx");
                        tables[ti].indexes.push(IndexDef {
                            name,
                            is_unique,
                            is_primary_key: false,
                            is_unique_constraint: false,
                            columns: cols,
                            included_columns,
                            filter_definition,
                        });
                    }
                }
            }
            "SqlForeignKeyConstraint" => {
                if let (Some(tref), Some(rtref)) = (
                    rel_first_ref(el, "DefiningTable"),
                    rel_first_ref(el, "ForeignTable"),
                ) {
                    let tp = split_dac_parts(&tref);
                    let rtp = split_dac_parts(&rtref);
                    if tp.len() >= 2
                        && rtp.len() >= 2
                        && let Some(&ti) = table_idx_by_key.get(&format!("{}.{}", tp[0], tp[1]).to_ascii_lowercase())
                    {
                        let columns: Vec<String> = rel_all_refs(el, "Columns")
                            .into_iter()
                            .filter_map(|r| split_dac_parts(&r).last().cloned())
                            .collect();
                        let ref_columns: Vec<String> = rel_all_refs(el, "ForeignColumns")
                            .into_iter()
                            .filter_map(|r| split_dac_parts(&r).last().cloned())
                            .collect();
                        let name = parse_inline_or_elem_name(el, "FK_Ref");
                        let delete_action = match child_prop(el, "DeleteAction").as_deref() {
                            Some("1") => "CASCADE",
                            Some("2") => "SET NULL",
                            Some("3") => "SET DEFAULT",
                            _ => "NO ACTION",
                        }
                        .to_string();
                        let update_action = match child_prop(el, "UpdateAction").as_deref() {
                            Some("1") => "CASCADE",
                            Some("2") => "SET NULL",
                            Some("3") => "SET DEFAULT",
                            _ => "NO ACTION",
                        }
                        .to_string();
                        tables[ti].foreign_keys.push(ForeignKeyDef {
                            name,
                            columns,
                            ref_schema: rtp[0].clone(),
                            ref_table: rtp[1].clone(),
                            ref_columns,
                            delete_action,
                            update_action,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    // Sort tables deterministically for repeatable output
    tables.sort_by(|a, b| a.schema.cmp(&b.schema).then_with(|| a.name.cmp(&b.name)));

    Ok(MigratedDatabase {
        name: db_name.to_string(),
        compatibility_level,
        collation_name,
        schemas,
        table_types,
        sequences,
        synonyms,
        tables,
        modules,
        warnings,
    })
}

pub fn decode_utf16le_bytes(bytes: &[u8]) -> Result<String, SqlError> {
    let (pairs, tail) = bytes.as_chunks::<2>();
    if !tail.is_empty() {
        return Err(SqlError::internal("Odd UTF-16 byte count in BCP field."));
    }
    char::decode_utf16(pairs.iter().copied().map(u16::from_le_bytes))
        .collect::<Result<String, _>>()
        .map_err(|_| SqlError::internal("Unpaired UTF-16 surrogate in BCP field."))
}

pub fn decode_bcp_rows(raw: &[u8], cols: &[&ColumnDef]) -> Result<Vec<Vec<SqlValue>>, SqlError> {
    if cols.is_empty() && !raw.is_empty() {
        return Err(SqlError::internal("BCP payload has no loadable columns."));
    }
    let mut pos = 0usize;
    let mut rows = Vec::new();
    while pos < raw.len() {
        let mut row = Vec::with_capacity(cols.len());
        for col in cols {
            let start = pos;
            let value = read_bcp_col(raw, &mut pos, col)?;
            if pos <= start || (!col.nullable && value.is_null()) {
                return Err(SqlError::internal(format!("Invalid BCP field '{}' at offset {start}.", col.name)));
            }
            row.push(value);
        }
        rows.push(row);
    }
    Ok(rows)
}

fn read_bcp_slice<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8], SqlError> {
    if len > buf.len().saturating_sub(*pos) {
        return Err(SqlError::internal(format!(
            "Unexpected EOF in .BCP stream at offset {} (needed {len}, len {})",
            *pos,
            buf.len()
        )));
    }
    let out = &buf[*pos..*pos + len];
    *pos += len;
    Ok(out)
}

fn read_prefixed_field<'a>(buf: &'a [u8], pos: &mut usize, width: usize) -> Result<Option<&'a [u8]>, SqlError> {
    let n = read_bcp_slice(buf, pos, 1)?[0];
    if n == 0xff {
        return Ok(None);
    }
    if usize::from(n) != width {
        return Err(SqlError::internal(format!("Invalid BCP width {n}, expected {width}.")));
    }
    read_bcp_slice(buf, pos, width).map(Some)
}

fn read_bcp_col(buf: &[u8], pos: &mut usize, col: &ColumnDef) -> Result<SqlValue, SqlError> {
    let ty = col.type_name.to_ascii_lowercase();

    // Empirically verified DacFx BCP framing rules:
    // 1. Always 8-byte u64 prefix (0xFFFF_FFFF_FFFF_FFFF = NULL) for MAX/LOB types
    if col.is_max
        || col.max_length < 0
        || matches!(ty.as_str(), "xml" | "text" | "ntext" | "image" | "hierarchyid" | "geometry" | "geography")
    {
        let lb = read_bcp_slice(buf, pos, 8)?;
        let len = u64::from_le_bytes(lb.try_into().unwrap());
        if len == u64::MAX {
            return Ok(SqlValue::Null);
        }
        let size = usize::try_from(len).map_err(|_| SqlError::internal("BCP field too large."))?;
        let data = read_bcp_slice(buf, pos, size)?;
        if matches!(ty.as_str(), "varbinary" | "image") {
            return Ok(SqlValue::Binary(data.to_vec()));
        }
        return Ok(SqlValue::String(decode_utf16le_bytes(data)?));
    }

    // 2. Always 1-byte length prefix (even when NOT NULL) for bit, decimal, numeric, uniqueidentifier
    let prefixed_width = match ty.as_str() {
        "bit" => Some(1),
        "decimal" | "numeric" => Some(19),
        "uniqueidentifier" => Some(16),
        _ => None,
    };
    if let Some(width) = prefixed_width {
        let Some(b) = read_prefixed_field(buf, pos, width)? else {
            return Ok(SqlValue::Null);
        };
        return match ty.as_str() {
            "bit" if b[0] <= 1 => Ok(SqlValue::Bit(b[0] == 1)),
            "bit" => Err(SqlError::internal("Invalid BCP bit.")),
            "uniqueidentifier" => Ok(SqlValue::Guid(uuid::Uuid::from_bytes_le(b.try_into().unwrap()).into_bytes())),
            _ => {
                let (precision, scale, sign) = (b[0], b[1], b[2]);
                let magnitude = u128::from_le_bytes(b[3..].try_into().unwrap());
                if !(1..=38).contains(&precision) || scale > precision || sign > 1
                    || precision != col.precision || scale != col.scale
                    || magnitude >= 10u128.pow(precision.into())
                {
                    return Err(SqlError::internal("Invalid or incompatible BCP decimal."));
                }
                let n = i128::try_from(magnitude).map_err(|_| SqlError::internal("BCP decimal overflow."))?;
                Ok(SqlValue::Decimal(SqlDecimal::new(if sign == 0 { -n } else { n }, scale)?))
            }
        };
    }

    // 3. Always 2-byte u16 length prefix for varchar, nvarchar, binary, varbinary (non-MAX)
    //    For char/nchar: 2-byte prefix when nullable, 0-byte fixed 2*n bytes when NOT NULL
    match ty.as_str() {
        "varchar" | "nvarchar" => {
            let lb = read_bcp_slice(buf, pos, 2)?;
            let len = u16::from_le_bytes([lb[0], lb[1]]);
            if len == u16::MAX {
                return Ok(SqlValue::Null);
            }
            let data = read_bcp_slice(buf, pos, len as usize)?;
            return Ok(SqlValue::String(decode_utf16le_bytes(data)?));
        }
        "char" | "nchar" => {
            let byte_len = if col.nullable {
                let lb = read_bcp_slice(buf, pos, 2)?;
                let len = u16::from_le_bytes([lb[0], lb[1]]);
                if len == u16::MAX {
                    return Ok(SqlValue::Null);
                }
                len as usize
            } else {
                (col.max_length.max(1) as usize) * 2
            };
            let data = read_bcp_slice(buf, pos, byte_len)?;
            return Ok(SqlValue::String(decode_utf16le_bytes(data)?));
        }
        "binary" | "varbinary" => {
            let lb = read_bcp_slice(buf, pos, 2)?;
            let len = u16::from_le_bytes([lb[0], lb[1]]);
            if len == u16::MAX {
                return Ok(SqlValue::Null);
            }
            let data = read_bcp_slice(buf, pos, len as usize)?;
            return Ok(SqlValue::Binary(data.to_vec()));
        }
        _ => {}
    }

    // 4. Fixed-width numeric, money, float, date/time types:
    //    1-byte prefix (0xFF = NULL) if nullable; 0-byte prefix if NOT NULL
    let fixed_len: usize = match ty.as_str() {
        "tinyint" => 1,
        "smallint" => 2,
        "int" | "real" | "smallmoney" | "smalldatetime" => 4,
        "bigint" | "float" | "money" | "datetime" | "datetime2" => 8,
        "date" => 3,
        "time" => 5,
        "datetimeoffset" => 10,
        _ => return Err(SqlError::internal(format!("Unsupported BCP type '{ty}'."))),
    };
    let slice = if col.nullable {
        let Some(data) = read_prefixed_field(buf, pos, fixed_len)? else {
            return Ok(SqlValue::Null);
        };
        data
    } else {
        read_bcp_slice(buf, pos, fixed_len)?
    };

    match ty.as_str() {
        "tinyint" => Ok(SqlValue::TinyInt(slice[0])),
        "smallint" => Ok(SqlValue::SmallInt(i16::from_le_bytes([slice[0], slice[1]]))),
        "int" => Ok(SqlValue::Int(i32::from_le_bytes(
            slice[..4].try_into().unwrap(),
        ))),
        "bigint" => Ok(SqlValue::BigInt(i64::from_le_bytes(
            slice[..8].try_into().unwrap(),
        ))),
        "real" => Ok(SqlValue::Real(f32::from_le_bytes(
            slice[..4].try_into().unwrap(),
        ))),
        "float" => Ok(SqlValue::Float(f64::from_le_bytes(
            slice[..8].try_into().unwrap(),
        ))),
        "smallmoney" => {
            let v = i32::from_le_bytes(slice[..4].try_into().unwrap()) as i128;
            Ok(SqlValue::Decimal(SqlDecimal::new(v, 4)?))
        }
        "money" => {
            let hi = i32::from_le_bytes(slice[..4].try_into().unwrap()) as i64;
            let lo = u32::from_le_bytes(slice[4..8].try_into().unwrap()) as i64;
            let v = ((hi << 32) | lo) as i128;
            Ok(SqlValue::Decimal(SqlDecimal::new(v, 4)?))
        }
        // DacFx fixtures use five bytes of 100 ns ticks even for TIME(3).
        // Keep the BCP framing separate from the column's declared scale.
        "date" | "time" | "smalldatetime" | "datetime" | "datetime2" | "datetimeoffset" => {
            let payload = match ty.as_str() {
                "date" => SqlType::Date,
                "time" => SqlType::Time(7),
                "smalldatetime" => SqlType::SmallDateTime,
                "datetime" => SqlType::DateTime,
                "datetime2" => SqlType::DateTime2(7),
                _ => SqlType::DateTimeOffset(7),
            };
            decode_temporal_payload(&payload, slice, OffsetBasis::Local)
                .map_err(|_| SqlError::internal(format!("Invalid BCP {ty} field.")))
        }
        _ => Err(SqlError::internal(format!("Unsupported BCP type '{ty}'."))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(ty: &str) -> ColumnDef {
        let doc = roxmltree::Document::parse("<Element/>").unwrap();
        let mut col = parse_column_from_element(doc.root_element(), "v".into()).unwrap();
        col.type_name = ty.into();
        col
    }

    #[test]
    fn finite_float_literals_roundtrip_through_storage() {
        use crate::ddl_emit::format_sql_literal;
        use crate::loader::first_rs;
        let engine = Engine::new(pockettsql_catalog::Instance::in_memory().unwrap());
        let mut session = engine.open_session("master", "sa").unwrap();
        session.execute_batch("CREATE TABLE nums (v FLOAT, r REAL);").unwrap();
        for (v,r) in [(f64::MAX,f32::MAX), (f64::MIN_POSITIVE, f32::MIN_POSITIVE),
                      (-1.2345678901234567, -1.2345678), (1e20, 1e20)] {
            let wide = format_sql_literal(&SqlValue::Float(v), &column("float")).unwrap();
            let narrow = format_sql_literal(&SqlValue::Real(r), &column("real")).unwrap();
            let out = session.execute_batch(&format!(
                "DELETE FROM nums; INSERT INTO nums VALUES ({wide},{narrow}); SELECT v,r FROM nums;"
            )).unwrap();
            assert_eq!(first_rs(&out).unwrap().rows[0], [SqlValue::Float(v), SqlValue::Real(r)]);
        }
    }

    #[test]
    fn lossy_literals_fail_before_execution() {
        use crate::ddl_emit::format_sql_literal;
        for v in [SqlValue::Float(f64::NAN), SqlValue::Float(f64::NEG_INFINITY), SqlValue::Real(f32::INFINITY)] {
            assert!(format_sql_literal(&v, &column("float")).is_err());
        }
        for ty in ["geometry", "geography", "sql_variant"] {
            assert!(format_sql_literal(&SqlValue::String("x".into()), &column(ty)).is_err());
            assert_eq!(format_sql_literal(&SqlValue::Null, &column(ty)).unwrap(), "NULL");
        }
    }

    #[test]
    fn invalid_temporal_fields_never_clamp_or_wrap() {
        for (ty, bytes) in [
            ("date", vec![255; 3]),
            ("datetime", i64::from(i32::MAX).to_le_bytes().to_vec()),
            ("datetime", vec![0,0,0,0,255,255,255,255]),
            ("smalldatetime", vec![0,0,160,5]),
            ("time", 864_000_000_000u64.to_le_bytes()[..5].to_vec()),
            ("datetime2", vec![255; 8]),
            ("datetimeoffset", vec![0,0,0,0,0,1,0,0,73,3]),
            ("datetimeoffset", vec![0,0,0,0,0,0,0,0,1,0]),
        ] {
            let mut col = column(ty);
            col.nullable = false;
            assert!(decode_bcp_rows(&bytes, &[&col]).is_err(), "{ty}");
            col.nullable = true;
            let mut prefixed = vec![u8::try_from(bytes.len()).unwrap()];
            prefixed.extend(bytes);
            assert!(decode_bcp_rows(&prefixed, &[&col]).is_err(), "{ty}");
        }
    }

    #[test]
    fn rejects_malformed_frames_and_text() {
        assert!(decode_bcp_rows(&[1], &[]).is_err());
        for (ty, width) in [("bit", 1), ("int", 4), ("uniqueidentifier", 16), ("numeric", 19)] {
            let col = column(ty);
            for n in 0..255u8 {
                if n != width {
                    let mut raw = vec![0; usize::from(n) + 1];
                    raw[0] = n;
                    assert!(decode_bcp_rows(&raw, &[&col]).is_err(), "{ty} {n}");
                }
            }
            assert_eq!(decode_bcp_rows(&[255], &[&col]).unwrap(), vec![vec![SqlValue::Null]]);
            let mut required = col;
            required.nullable = false;
            assert!(decode_bcp_rows(&[255], &[&required]).is_err());
        }
        assert!(decode_bcp_rows(&[1, 2], &[&column("bit")]).is_err());
        assert!(decode_bcp_rows(&[1, 0, 65], &[&column("nvarchar")]).is_err());
        assert!(decode_bcp_rows(&[2, 0, 0, 216], &[&column("nvarchar")]).is_err());
        let bytes = (u64::MAX - 1).to_le_bytes();
        assert!(decode_bcp_rows(&bytes, &[&column("image")]).is_err());
    }

    #[test]
    fn decimal_checks_sign_metadata_and_unsigned_magnitude_before_conversion() {
        let mut col = column("decimal");
        col.precision = 38;
        col.scale = 2;
        let decode = |p, s, sign, mag: u128| {
            let mut raw = vec![19, p, s, sign];
            raw.extend_from_slice(&mag.to_le_bytes());
            decode_bcp_rows(&raw, &[&col])
        };
        let limit = 10u128.pow(38);
        assert_eq!(decode(38,2,0,limit-1).unwrap()[0][0],
            SqlValue::Decimal(SqlDecimal::new(1 - 10i128.pow(38), 2).unwrap()));
        for mag in [limit, 1 << 127, u128::MAX] {
            assert!(decode(38,2,0,mag).is_err());
        }
        assert!(decode(38,2,2,0).is_err());
        assert!(decode(37,2,1,0).is_err());
        assert!(decode(38,3,1,0).is_err());
    }
}
