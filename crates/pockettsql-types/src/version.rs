#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SqlServerVersion {
    Sql2016,
    Sql2017,
    Sql2019,
    #[default]
    Sql2022,
    Sql2025,
    AzureSql,
}

impl SqlServerVersion {
    pub fn parse_profile(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "2016" | "sql2016" | "130" => Ok(Self::Sql2016),
            "2017" | "sql2017" | "140" => Ok(Self::Sql2017),
            "2019" | "sql2019" | "150" => Ok(Self::Sql2019),
            "2022" | "sql2022" | "160" => Ok(Self::Sql2022),
            "2025" | "sql2025" | "170" => Ok(Self::Sql2025),
            "azure" | "azuresql" | "sqlazure" => Ok(Self::AzureSql),
            other => Err(format!(
                "Unsupported --sql-version '{other}'. Valid values: 2016, 2017, 2019, 2022, 2025, azure."
            )),
        }
    }

    pub fn default_compat_level(self) -> i32 {
        match self {
            Self::Sql2016 => 130,
            Self::Sql2017 => 140,
            Self::Sql2019 => 150,
            Self::Sql2022 => 160,
            Self::Sql2025 => 170,
            Self::AzureSql => 160,
        }
    }

    pub fn product_version(self) -> &'static str {
        match self {
            Self::Sql2016 => "13.0.6404.1",
            Self::Sql2017 => "14.0.3465.1",
            Self::Sql2019 => "15.0.4385.2",
            Self::Sql2022 => "16.0.1000.6",
            Self::Sql2025 => "17.0.1000.7",
            Self::AzureSql => "12.0.2000.8",
        }
    }

    pub fn product_major_version(self) -> &'static str {
        match self {
            Self::Sql2016 => "13",
            Self::Sql2017 => "14",
            Self::Sql2019 => "15",
            Self::Sql2022 => "16",
            Self::Sql2025 => "17",
            Self::AzureSql => "12",
        }
    }

    pub fn product_minor_version(self) -> &'static str {
        "0"
    }

    pub fn product_build(self) -> &'static str {
        match self {
            Self::Sql2016 => "6404",
            Self::Sql2017 => "3465",
            Self::Sql2019 => "4385",
            Self::Sql2022 => "1000",
            Self::Sql2025 => "1000",
            Self::AzureSql => "2000",
        }
    }

    pub fn product_level(self) -> &'static str {
        match self {
            Self::Sql2016 => "SP3",
            Self::Sql2017 | Self::Sql2019 | Self::Sql2022 | Self::Sql2025 | Self::AzureSql => "RTM",
        }
    }

    pub fn edition(self) -> &'static str {
        match self {
            Self::AzureSql => "SQL Azure",
            Self::Sql2025 => "Enterprise Developer Edition (64-bit)",
            _ => "Developer Edition (64-bit)",
        }
    }

    pub fn engine_edition(self) -> i64 {
        match self {
            Self::AzureSql => 5,
            _ => 3,
        }
    }

    pub fn db_internal_version(self) -> i64 {
        match self {
            Self::Sql2016 => 852,
            Self::Sql2017 => 869,
            Self::Sql2019 => 904,
            Self::Sql2022 => 957,
            Self::Sql2025 => 995,
            Self::AzureSql => 957,
        }
    }

    pub fn resource_version(self) -> &'static str {
        match self {
            Self::Sql2016 => "13.00.6404",
            Self::Sql2017 => "14.00.3465",
            Self::Sql2019 => "15.00.4385",
            Self::Sql2022 => "16.00.1000",
            Self::Sql2025 => "17.00.1000",
            Self::AzureSql => "12.00.2000",
        }
    }

    pub fn loginack_prog_version(self) -> [u8; 4] {
        match self {
            Self::Sql2016 => [13, 0, 0x19, 0x04],
            Self::Sql2017 => [14, 0, 0x0D, 0x89],
            Self::Sql2019 => [15, 0, 0x11, 0x21],
            Self::Sql2022 => [16, 0, 0x03, 0xE8],
            Self::Sql2025 => [17, 0, 0x03, 0xE8],
            Self::AzureSql => [12, 0, 0x07, 0xD0],
        }
    }

    pub fn version_banner(self) -> String {
        match self {
            Self::Sql2016 => "Microsoft SQL Server 2016 (SP3) - 13.0.6404.1 (pockettsql on SQLite)".into(),
            Self::Sql2017 => "Microsoft SQL Server 2017 (RTM) - 14.0.3465.1 (pockettsql on SQLite)".into(),
            Self::Sql2019 => "Microsoft SQL Server 2019 (RTM) - 15.0.4385.2 (pockettsql on SQLite)".into(),
            Self::Sql2022 => "Microsoft SQL Server 2022 (RTM) - 16.0.1000.6 (pockettsql on SQLite)".into(),
            Self::Sql2025 => "Microsoft SQL Server 2025 (RTM) - 17.0.1000.7 (pockettsql on SQLite)".into(),
            Self::AzureSql => "Microsoft SQL Azure (RTM) - 12.0.2000.8 (pockettsql on SQLite)".into(),
        }
    }
}

thread_local! {
    static JSON_TYPE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Whether the server of the request on this thread has the types json and vector.
pub fn has_json_type() -> bool {
    JSON_TYPE.get()
}

/// The version of the server of the requests on this thread, until the guard is dropped.
#[must_use]
pub struct ServerTypes(bool);

impl ServerTypes {
    pub fn enter(version: SqlServerVersion) -> Self {
        Self(JSON_TYPE.replace(matches!(version, SqlServerVersion::Sql2025 | SqlServerVersion::AzureSql)))
    }
}

impl Drop for ServerTypes {
    fn drop(&mut self) {
        JSON_TYPE.set(self.0);
    }
}
