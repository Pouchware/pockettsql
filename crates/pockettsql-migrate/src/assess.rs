use std::path::Path;

use pockettsql_parser::parse_batch;
use serde::{Deserialize, Serialize};

use crate::bacpac::parse_bacpac_model;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssessSeverity {
    Supported,
    Warning,
    Unsupported,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssessFinding {
    pub severity: AssessSeverity,
    pub category: String,
    pub location: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssessReport {
    pub target: String,
    pub total_items: usize,
    pub supported: usize,
    pub warnings: usize,
    pub unsupported: usize,
    pub compatibility_percent: f64,
    pub findings: Vec<AssessFinding>,
}

impl AssessReport {
    pub fn format_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "pockettsql compatibility assessment: {}\n  total={} supported={} warnings={} unsupported={} compatibility={:.1}%\n",
            self.target,
            self.total_items,
            self.supported,
            self.warnings,
            self.unsupported,
            self.compatibility_percent
        ));
        for f in &self.findings {
            let sev = match f.severity {
                AssessSeverity::Supported => "OK",
                AssessSeverity::Warning => "WARN",
                AssessSeverity::Unsupported => "UNSUPPORTED",
            };
            out.push_str(&format!(
                "  [{sev}] {} ({}): {}\n",
                f.category, f.location, f.message
            ));
        }
        out
    }
}

pub fn split_go_batches(sql: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut start_line = 1usize;
    for (idx, line) in sql.lines().enumerate() {
        let line_no = idx + 1;
        if line.trim().eq_ignore_ascii_case("GO") {
            if !cur.trim().is_empty() {
                out.push((start_line, std::mem::take(&mut cur)));
            } else {
                cur.clear();
            }
            start_line = line_no + 1;
        } else {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    if !cur.trim().is_empty() {
        out.push((start_line, cur));
    }
    out
}

fn check_caveats(sql: &str, location: &str, findings: &mut Vec<AssessFinding>) -> AssessSeverity {
    let up = sql.to_ascii_uppercase();
    if up.contains("CREATE ASSEMBLY") || up.contains("EXTERNAL NAME") {
        findings.push(AssessFinding {
            severity: AssessSeverity::Unsupported,
            category: "CLR".into(),
            location: location.into(),
            message: "SQL CLR assemblies / EXTERNAL NAME modules cannot execute in pockettsql.".into(),
        });
        return AssessSeverity::Unsupported;
    }
    if up.contains("XP_CMDSHELL") {
        findings.push(AssessFinding {
            severity: AssessSeverity::Unsupported,
            category: "ExtendedProc".into(),
            location: location.into(),
            message: "xp_cmdshell OS execution is disabled/unsupported in pockettsql.".into(),
        });
        return AssessSeverity::Unsupported;
    }
    if up.contains("CREATE EVENT SESSION") || up.contains("CREATE REMOTE SERVICE BINDING") {
        findings.push(AssessFinding {
            severity: AssessSeverity::Unsupported,
            category: "ServerFeature".into(),
            location: location.into(),
            message: "Extended Events / remote service binding DDL is not supported.".into(),
        });
        return AssessSeverity::Unsupported;
    }
    let mut sev = AssessSeverity::Supported;
    if up.contains("FILESTREAM") {
        findings.push(AssessFinding {
            severity: AssessSeverity::Warning,
            category: "Storage".into(),
            location: location.into(),
            message: "FILESTREAM attribute maps to standard BLOB/VARBINARY storage.".into(),
        });
        sev = AssessSeverity::Warning;
    }
    if up.contains("COLUMNSTORE") {
        findings.push(AssessFinding {
            severity: AssessSeverity::Warning,
            category: "Columnstore".into(),
            location: location.into(),
            message: "Columnstore index syntax is stored as row-oriented index/metadata.".into(),
        });
        sev = AssessSeverity::Warning;
    }
    if up.contains("OPENROWSET") {
        findings.push(AssessFinding {
            severity: AssessSeverity::Warning,
            category: "AdHocDistributed".into(),
            location: location.into(),
            message: "OPENROWSET bulk/ad-hoc external sources require review; use linked servers or OPENQUERY.".into(),
        });
        sev = AssessSeverity::Warning;
    }
    if up.contains("XML SCHEMA COLLECTION") {
        findings.push(AssessFinding {
            severity: AssessSeverity::Warning,
            category: "XmlSchema".into(),
            location: location.into(),
            message: "Typed XML schema collections degrade to untyped XML storage.".into(),
        });
        sev = AssessSeverity::Warning;
    }
    sev
}

pub fn assess_sql_text(target: &str, sql: &str) -> AssessReport {
    let batches = split_go_batches(sql);
    let mut findings = Vec::new();
    let mut total_items = 0usize;
    let mut supported = 0usize;
    let mut warnings = 0usize;
    let mut unsupported = 0usize;

    for (start_line, batch_sql) in batches {
        let loc = format!("line {start_line}");
        let caveat_sev = check_caveats(&batch_sql, &loc, &mut findings);
        if caveat_sev == AssessSeverity::Unsupported {
            total_items += 1;
            unsupported += 1;
            continue;
        }
        match parse_batch(&batch_sql) {
            Ok(parsed) => {
                let stmts = parsed.statements.len().max(1);
                total_items += stmts;
                if caveat_sev == AssessSeverity::Warning {
                    warnings += 1;
                    supported += stmts.saturating_sub(1);
                } else {
                    supported += stmts;
                }
            }
            Err(err) => {
                total_items += 1;
                unsupported += 1;
                findings.push(AssessFinding {
                    severity: AssessSeverity::Unsupported,
                    category: "ParseError".into(),
                    location: loc,
                    message: format!("Syntax/statement not yet supported: {}", err.message),
                });
            }
        }
    }

    let pct = if total_items == 0 {
        100.0
    } else {
        ((supported as f64 + warnings as f64 * 0.5) / total_items as f64) * 100.0
    };
    AssessReport {
        target: target.into(),
        total_items,
        supported,
        warnings,
        unsupported,
        compatibility_percent: (pct * 10.0).round() / 10.0,
        findings,
    }
}

pub fn assess_file(path: &Path) -> Result<AssessReport, String> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "bacpac" {
        let file = std::fs::File::open(path).map_err(|e| format!("Failed to open {}: {e}", path.display()))?;
        let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("Invalid .bacpac zip: {e}"))?;
        let mut model_xml = String::new();
        {
            use std::io::Read;
            let mut mf = zip
                .by_name("model.xml")
                .map_err(|e| format!("Missing model.xml inside .bacpac: {e}"))?;
            mf.read_to_string(&mut model_xml)
                .map_err(|e| format!("Failed reading model.xml: {e}"))?;
        }
        let db_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("bacpac");
        let model = parse_bacpac_model(db_name, &model_xml).map_err(|e| e.message)?;
        let mut findings = Vec::new();
        let mut total_items = 0usize;
        let mut supported = 0usize;
        let mut warnings = 0usize;
        let mut unsupported = 0usize;

        for t in &model.tables {
            total_items += 1;
            let ddl = crate::ddl_emit::emit_create_table(t);
            if parse_batch(&ddl).is_ok() {
                supported += 1;
            } else {
                unsupported += 1;
                findings.push(AssessFinding {
                    severity: AssessSeverity::Unsupported,
                    category: "TableDdl".into(),
                    location: format!("{}.{}", t.schema, t.name),
                    message: "Table DDL could not be parsed by pockettsql.".into(),
                });
            }
        }
        for m in &model.modules {
            total_items += 1;
            let loc = format!("{}.{}", m.schema, m.name);
            let caveat = check_caveats(&m.definition, &loc, &mut findings);
            if caveat == AssessSeverity::Unsupported {
                unsupported += 1;
                continue;
            }
            if parse_batch(&m.definition).is_ok() {
                if caveat == AssessSeverity::Warning {
                    warnings += 1;
                } else {
                    supported += 1;
                }
            } else {
                unsupported += 1;
                findings.push(AssessFinding {
                    severity: AssessSeverity::Unsupported,
                    category: "ModuleDdl".into(),
                    location: loc,
                    message: "Stored module body uses unsupported syntax.".into(),
                });
            }
        }
        let pct = if total_items == 0 {
            100.0
        } else {
            ((supported as f64 + warnings as f64 * 0.5) / total_items as f64) * 100.0
        };
        return Ok(AssessReport {
            target: path.display().to_string(),
            total_items,
            supported,
            warnings,
            unsupported,
            compatibility_percent: (pct * 10.0).round() / 10.0,
            findings,
        });
    }

    let sql = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read SQL script {}: {e}", path.display()))?;
    Ok(assess_sql_text(&path.display().to_string(), &sql))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assess_sql_and_json_report() {
        let sql = r#"
CREATE TABLE dbo.Orders (id INT PRIMARY KEY, amt DECIMAL(10, 2) CHECK (amt > 0));
GO
CREATE PROCEDURE dbo.usp_AddOrder @amt DECIMAL(10,2) AS
BEGIN
    INSERT INTO dbo.Orders VALUES (1, @amt);
END;
GO
CREATE ASSEMBLY MyClrAsm FROM 0x4D5A WITH PERMISSION_SET = SAFE;
GO
"#;
        let rep = assess_sql_text("sample.sql", sql);
        assert_eq!(rep.supported, 2);
        assert_eq!(rep.unsupported, 1);
        assert!(rep.compatibility_percent > 60.0 && rep.compatibility_percent < 75.0);
        let text = rep.format_text();
        assert!(text.contains("CLR"));
        let json = serde_json::to_string_pretty(&rep).unwrap();
        assert!(json.contains("\"unsupported\": 1"));
    }
}
