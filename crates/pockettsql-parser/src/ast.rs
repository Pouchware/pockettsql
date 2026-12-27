use pockettsql_types::SqlType;

/// How a module definition treats an object with the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleWrite {
    Create,
    CreateOrAlter,
    Alter,
}

impl ModuleWrite {
    pub fn replaces(self) -> bool {
        self != Self::Create
    }
}

/// Statements in text order with the line on which each one starts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StmtList {
    stmts: Vec<Stmt>,
    lines: Vec<i32>,
}

impl StmtList {
    pub(crate) fn push(&mut self, stmt: Stmt, line: i32) {
        self.stmts.push(stmt);
        self.lines.push(line);
    }

    pub(crate) fn single(stmt: Stmt, line: i32) -> Self {
        Self { stmts: vec![stmt], lines: vec![line] }
    }

    pub(crate) fn stmts_mut(&mut self) -> &mut [Stmt] {
        &mut self.stmts
    }

    /// The line of a statement. A list that the parser made up from one
    /// statement has none, so the line of that statement applies.
    pub fn line(&self, index: usize) -> Option<i32> {
        self.lines.get(index).copied()
    }
}

impl std::ops::Deref for StmtList {
    type Target = [Stmt];

    fn deref(&self) -> &[Stmt] {
        &self.stmts
    }
}

impl From<Vec<Stmt>> for StmtList {
    fn from(stmts: Vec<Stmt>) -> Self {
        Self { stmts, lines: Vec::new() }
    }
}

impl FromIterator<Stmt> for StmtList {
    fn from_iter<T: IntoIterator<Item = Stmt>>(stmts: T) -> Self {
        Vec::from_iter(stmts).into()
    }
}

impl<'a> IntoIterator for &'a StmtList {
    type Item = &'a Stmt;
    type IntoIter = std::slice::Iter<'a, Stmt>;

    fn into_iter(self) -> Self::IntoIter {
        self.stmts.iter()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    pub statements: StmtList,
    pub variables: crate::Variables,
    /// The last SET PARSEONLY. It applies to the whole batch.
    pub parse_only: Option<bool>,
    /// Database qualifiers ignored on temporary objects during batch compilation (INFO 2701).
    pub ignored_databases: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ObjectName {
    pub parts: Vec<String>,
    /// `database..name`: an error shows the name without a schema.
    pub omits_schema: bool,
}

impl PartialEq for ObjectName {
    fn eq(&self, other: &Self) -> bool {
        self.parts == other.parts
    }
}

impl Eq for ObjectName {}

impl std::hash::Hash for ObjectName {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.parts.hash(state);
    }
}

impl From<Vec<String>> for ObjectName {
    fn from(parts: Vec<String>) -> Self {
        Self { parts, omits_schema: false }
    }
}

impl ObjectName {
    pub fn single(name: impl Into<String>) -> Self {
        vec![name.into()].into()
    }

    pub fn table_name(&self) -> &str {
        self.parts.last().map(|s| s.as_str()).unwrap_or("")
    }

    pub fn schema_name(&self) -> Option<&str> {
        if self.parts.len() >= 2 {
            Some(self.parts[self.parts.len() - 2].as_str())
        } else {
            None
        }
    }

    pub fn db_name(&self) -> Option<&str> {
        if self.parts.len() >= 3 {
            Some(self.parts[self.parts.len() - 3].as_str())
        } else {
            None
        }
    }

    /// Lossless T-SQL spelling for names persisted in catalogs or replay SQL.
    /// display() is for diagnostics and cannot represent identifier boundaries.
    pub fn quoted(&self) -> String {
        self.parts.iter()
            .map(|part| format!("[{}]", part.replace(']', "]]")))
            .collect::<Vec<_>>()
            .join(".")
    }

    pub fn display(&self) -> String {
        if let ([front @ .., _, name], true) = (self.parts.as_slice(), self.omits_schema) {
            return format!("{}..{name}", front.join("."));
        }
        self.parts.join(".")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransactionName {
    Identifier(String),
    Variable(String),
}

/// An option of ALTER DATABASE SET, as the column of `sys.databases` that shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseOption {
    pub word: String,
    pub column: &'static str,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilegroupChange {
    Add(String),
    Remove(String),
    Modify { name: String, default: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileChange {
    Remove(String),
    Modify(String),
}

/// Termination clause of `ALTER DATABASE ... SET ... WITH ...`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerminationMode {
    #[default]
    None,
    Immediate,
    NoWait,
    After(u32),
}

impl TerminationMode {
    #[inline]
    pub fn is_specified(self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Stmt {
    Select(SelectStmt),
    Insert(InsertStmt),
    InsertBulk {
        table: ObjectName,
        columns: Vec<(String, SqlType)>,
        keep_identity: bool,
        check_constraints: bool,
        keep_nulls: bool,
        fire_triggers: bool,
    },
    Update(UpdateStmt),
    Delete(DeleteStmt),
    CreateDatabase {
        name: String,
        collation: Option<String>,
    },
    DropDatabase {
        name: String,
        if_exists: bool,
    },
    AlterDatabase {
        name: String,
        compatibility_level: Option<i32>,
        allow_snapshot_isolation: Option<bool>,
        read_committed_snapshot: Option<bool>,
        change_tracking: Option<bool>,
        change_tracking_retention_minutes: Option<i64>,
        change_tracking_auto_cleanup: Option<bool>,
        encryption: Option<bool>,
        collation: Option<String>,
        options: Vec<DatabaseOption>,
        rename: Option<String>,
        filegroup: Option<FilegroupChange>,
        file: Option<FileChange>,
        /// WITH ROLLBACK or NO_WAIT termination clause.
        termination: TerminationMode,
    },
    AlterScopedConfiguration {
        secondary: bool,
        /// None is CLEAR PROCEDURE_CACHE.
        setting: Option<(String, String)>,
        /// CLEAR PROCEDURE_CACHE names a plan.
        plan: bool,
    },
    UseDatabase {
        name: String,
    },
    CreateSchema {
        name: String,
        /// The objects and permissions that belong to the statement.
        elements: StmtList,
    },
    DropSchema {
        name: String,
        if_exists: bool,
    },
    CreateLogin {
        name: String,
        password: String,
    },
    AlterLogin {
        name: String,
        password: Option<String>,
        enable: Option<bool>,
        default_database: Option<String>,
    },
    AlterAuthorization {
        class: Option<String>,
        target: String,
        principal: String,
    },
    DropLogin {
        name: String,
        if_exists: bool,
    },
    CreateMasterKey {
        password: String,
    },
    CreateCertificate {
        name: String,
        subject: String,
    },
    CreateSymmetricKey {
        name: String,
        algorithm: String,
        encryptor_cert: Option<String>,
        password: Option<String>,
    },
    OpenSymmetricKey {
        name: String,
        decryptor_cert: Option<String>,
        password: Option<String>,
    },
    CloseSymmetricKey {
        name: Option<String>,
    },
    DropSymmetricKey {
        name: String,
        if_exists: bool,
    },
    CreateAsymmetricKey {
        name: String,
        algorithm: String,
        password: Option<String>,
    },
    DropAsymmetricKey {
        name: String,
        if_exists: bool,
    },
    CreateDatabaseEncryptionKey {
        algorithm: String,
        encryptor_cert: String,
    },
    DropDatabaseEncryptionKey,
    CreateColumnMasterKey {
        name: String,
        provider: String,
        key_path: String,
    },
    DropColumnMasterKey {
        name: String,
    },
    CreateColumnEncryptionKey {
        name: String,
        cmk_name: String,
        algorithm: String,
        encrypted_value: Vec<u8>,
    },
    DropColumnEncryptionKey {
        name: String,
    },
    CreateSequence {
        name: ObjectName,
        sql_type: Option<SqlType>,
        start_with: Option<i64>,
        increment_by: i64,
        min_value: Option<i64>,
        max_value: Option<i64>,
        cycle: bool,
        cache: SequenceCache,
    },
    DropSequence {
        name: ObjectName,
        if_exists: bool,
    },
    DeclareCursor {
        name: String,
        /// None follows the option CURSOR_DEFAULT of the database.
        is_global: Option<bool>,
        cursor: Box<CursorDefinition>,
    },
    DeclareCursorVar(String),
    SetCursorVar {
        var: String,
        cursor: Box<CursorDefinition>,
    },
    OpenCursor {
        name: String,
        is_global: bool,
        is_var: bool,
    },
    FetchCursor {
        orientation: FetchOrientation,
        name: String,
        is_global: bool,
        is_var: bool,
        into_vars: Vec<String>,
    },
    CloseCursor {
        name: String,
        is_global: bool,
        is_var: bool,
    },
    DeallocateCursor {
        name: String,
        is_global: bool,
        is_var: bool,
    },
    BackupDatabase {
        name: String,
        disk_path: String,
    },
    BackupLog {
        name: String,
        disk_path: String,
    },
    RestoreDatabase {
        name: String,
        disk_path: String,
        replace: bool,
        stop_at: Option<String>,
        recovery: bool,
    },
    RestoreLog {
        name: String,
        disk_path: String,
        stop_at: Option<String>,
        recovery: bool,
    },
    CreateTable(CreateTableStmt),
    DropTable {
        name: ObjectName,
        if_exists: bool,
    },
    DropTables {
        names: Vec<ObjectName>,
        if_exists: bool,
    },
    AlterTable(AlterTableStmt),
    CreateIndex(CreateIndexStmt),
    DropIndex {
        name: String,
        table: Option<ObjectName>,
        if_exists: bool,
    },
    CreateFullTextCatalog {
        name: String,
        is_default: bool,
    },
    DropFullTextCatalog {
        name: String,
    },
    CreateFullTextIndex {
        table: ObjectName,
        columns: Vec<String>,
        key_index: Option<String>,
        catalog: Option<String>,
    },
    DropFullTextIndex {
        table: ObjectName,
    },
    CreateSpatialIndex {
        name: String,
        table: ObjectName,
        column: String,
    },
    CreateMessageType {
        name: String,
        validation: String,
    },
    DropMessageType {
        name: String,
    },
    CreateContract {
        name: String,
        usages: Vec<(String, String)>,
    },
    DropContract {
        name: String,
    },
    CreateQueue {
        name: ObjectName,
        activation_status: bool,
        activation_proc: Option<ObjectName>,
        max_readers: i32,
    },
    AlterQueue {
        name: ObjectName,
        activation_status: Option<bool>,
        activation_proc: Option<ObjectName>,
        max_readers: Option<i32>,
    },
    DropQueue {
        name: ObjectName,
    },
    CreateUser {
        name: String,
        login: Option<String>,
        default_schema: Option<String>,
    },
    DropUser {
        name: String,
        if_exists: bool,
    },
    CreateRole {
        name: String,
    },
    DropRole {
        name: String,
        if_exists: bool,
    },
    AlterRole {
        role: String,
        add: bool,
        member: String,
    },
    CreateApplicationRole {
        name: String,
        password: String,
        default_schema: Option<String>,
    },
    AlterApplicationRole {
        name: String,
        new_name: Option<String>,
        password: Option<String>,
        default_schema: Option<String>,
    },
    DropApplicationRole {
        name: String,
        if_exists: bool,
    },
    CreateServerRole {
        name: String,
        authorization: Option<String>,
    },
    DropServerRole {
        name: String,
        if_exists: bool,
    },
    AlterServerRole {
        role: String,
        add: bool,
        member: String,
    },
    PermissionStmt {
        kind: PermKind,
        /// Each permission with the columns that it covers, or none for all.
        permissions: Vec<(String, Vec<String>)>,
        class: SecurableClass,
        target: Option<ObjectName>,
        principals: Vec<String>,
    },
    ExecuteAsUser(String),
    Revert,
    CreateSecurityPolicy {
        name: ObjectName,
        predicate_func: ObjectName,
        predicate_arg_col: String,
        target: ObjectName,
        enabled: bool,
    },
    DropSecurityPolicy {
        name: ObjectName,
        if_exists: bool,
    },
    XmlModifyVar {
        var: String,
        dml: String,
    },
    CreateService {
        name: String,
        queue: ObjectName,
        contracts: Vec<String>,
    },
    DropService {
        name: String,
    },
    BeginDialog {
        handle_var: String,
        from_service: String,
        to_service: Expr,
        contract: Option<String>,
    },
    SendOnConversation {
        handle: Expr,
        message_type: Option<String>,
        body: Option<Expr>,
    },
    ReceiveFromQueue {
        top: Option<Expr>,
        items: Vec<SelectItem>,
        queue: ObjectName,
        into_table: Option<String>,
        timeout_ms: Option<Expr>,
    },
    EndConversation {
        handle: Expr,
    },
    CreateProcedure(CreateProcedureStmt),
    DropProcedure {
        name: ObjectName,
        if_exists: bool,
    },
    CreateFunction(CreateFunctionStmt),
    DropFunction {
        name: ObjectName,
        if_exists: bool,
    },
    CreateTrigger(CreateTriggerStmt),
    DropTrigger {
        name: ObjectName,
        if_exists: bool,
        scope: Option<TriggerScope>,
    },
    ToggleTrigger {
        enable: bool,
        /// `ALTER TABLE t DISABLE TRIGGER x`.
        altered: bool,
        triggers: Option<Vec<ObjectName>>,
        scope: TriggerScope,
    },
    /// WITH CHANGE_TRACKING_CONTEXT belongs to the next statement.
    ChangeContext(Expr),
    /// The next statement gives a database to a temporary table.
    IgnoredDatabases(Vec<String>),
    AlterSequence {
        name: ObjectName,
        restart_with: Option<Option<i64>>,
        increment_by: Option<i64>,
        min_value: Option<Option<i64>>,
        max_value: Option<Option<i64>>,
        cycle: Option<bool>,
        cache: Option<SequenceCache>,
    },
    AlterSchemaTransfer {
        target_schema: String,
        object: ObjectName,
    },
    AlterUser {
        name: String,
        new_name: Option<String>,
        default_schema: Option<Option<String>>,
    },
    AlterIndex {
        index_name: Option<String>,
        table: ObjectName,
        action: AlterIndexAction,
        partition: Option<Expr>,
        /// The value of IGNORE_DUP_KEY, if the statement sets it.
        ignore_dup_key: Option<bool>,
    },
    AlterPartitionFunction {
        name: String,
        split_value: Option<Expr>,
        merge_value: Option<Expr>,
    },
    AlterPartitionScheme {
        name: String,
        next_used: Option<String>,
    },
    CreateView(CreateViewStmt),
    DropView {
        name: ObjectName,
        if_exists: bool,
    },
    CreateTypeTable {
        name: ObjectName,
        /// The parenthesized table body as the client wrote it.
        definition: String,
        columns: Vec<ColumnDef>,
        constraints: Vec<TableConstraint>,
    },
    CreateTypeAlias {
        name: ObjectName,
        base_type: SqlType,
        nullable: bool,
    },
    DropType {
        name: ObjectName,
        if_exists: bool,
    },
    CreateSynonym {
        name: ObjectName,
        target: ObjectName,
    },
    DropSynonym {
        name: ObjectName,
        if_exists: bool,
    },
    CreateDefault {
        name: ObjectName,
        definition: String,
    },
    DropDefault {
        name: ObjectName,
        if_exists: bool,
    },
    CreateRule {
        name: ObjectName,
        definition: String,
    },
    DropRule {
        name: ObjectName,
        if_exists: bool,
    },
    TruncateTable {
        name: ObjectName,
        /// The partitions to empty, or none for the whole table.
        partitions: Vec<PartitionRange>,
    },
    DbccCheckIdent {
        table: ObjectName,
        /// A number or a variable.
        reseed: Option<Expr>,
        noreseed: bool,
        no_infomsgs: bool,
        /// Written by the engine for replay: the number is the last value in
        /// use, even in a table that has not used any.
        last_value: bool,
    },
    Dbcc(DbccStmt),
    BulkInsert {
        table: ObjectName,
        path: String,
        field_terminator: String,
        row_terminator: String,
        first_row: usize,
        last_row: Option<usize>,
        keep_nulls: bool,
        fire_triggers: bool,
    },
    Label(String),
    Goto(String),
    WaitForDelay(Expr),
    WaitForTime(Expr),
    Checkpoint,
    Merge(MergeStmt),
    Declare(Vec<VarDecl>),
    DeclareTable {
        name: String,
        columns: Vec<ColumnDef>,
        constraints: Vec<TableConstraint>,
    },
    SetVar {
        name: String,
        value: Expr,
    },
    SelectAssign(SelectAssignStmt),
    SetOption(SetOptionStmt),
    If {
        condition: Expr,
        then_branch: StmtList,
        else_branch: Option<StmtList>,
    },
    While {
        condition: Expr,
        body: StmtList,
    },
    Break,
    Continue,
    BeginEnd(StmtList),
    TryCatch {
        try_body: StmtList,
        catch_body: StmtList,
    },
    BeginTran {
        name: Option<TransactionName>,
    },
    CommitTran {
        name: Option<TransactionName>,
    },
    RollbackTran {
        name: Option<TransactionName>,
    },
    SaveTran {
        name: TransactionName,
    },
    Exec(ExecStmt),
    Return(Option<Expr>),
    Print(Expr),
    Kill(i64),
    Throw(Option<(Expr, Expr, Expr)>),
    RaisError {
        message: Expr,
        severity: Expr,
        state: Expr,
        args: Vec<Expr>,
        /// WITH SETERROR: @@ERROR changes at any severity.
        set_error: bool,
        /// WITH LOG: allows the severities above 18.
        log: bool,
    },
    UpdateStatistics {
        target: ObjectName,
    },
    CreatePartitionFunction {
        name: String,
        input_type: SqlType,
        range_right: bool,
        values: Vec<Expr>,
    },
    DropPartitionFunction {
        name: String,
    },
    CreatePartitionScheme {
        name: String,
        function_name: String,
        /// One filegroup takes every partition.
        all: bool,
        filegroups: Vec<String>,
    },
    DropPartitionScheme {
        name: String,
    },
    CreateStatistics {
        name: String,
        table: ObjectName,
        columns: Vec<String>,
        where_clause: Option<Expr>,
    },
    DropStatistics {
        targets: Vec<(ObjectName, String)>,
    },
    NoOp,
}

/// How a cursor follows the changes of its rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorKind {
    Static,
    Keyset,
    Dynamic,
    FastForward,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CursorDefinition {
    pub kind: Option<CursorKind>,
    pub scroll: bool,
    pub forward_only: bool,
    pub read_only: bool,
    /// The columns of `FOR UPDATE OF`.
    pub update_of: Option<Vec<String>>,
    pub query: SelectStmt,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FetchOrientation {
    Next,
    Prior,
    First,
    Last,
    Absolute(Box<Expr>),
    Relative(Box<Expr>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct VarDecl {
    pub name: String,
    pub sql_type: SqlType,
    pub init: Option<Expr>,
    pub table_type: Option<ObjectName>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DbccStmt {
    FreeProcCache {
        no_infomsgs: bool,
    },
    DropCleanBuffers {
        no_infomsgs: bool,
    },
    UserOptions { no_infomsgs: bool },
    ShowStatistics {
        table: ObjectName,
        target: String,
        option: Option<String>,
    },
    OpenTran {
        database: Option<String>,
        table_results: bool,
        no_infomsgs: bool,
    },
    InputBuffer {
        spid: i64,
    },
    ShrinkDatabase {
        database: String,
        target_percent: Option<i64>,
    },
    ShrinkFile {
        file: String,
        target_size: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct SetOptionStmt {
    pub option: String,
    pub value: String,
    pub value_expr: Option<Expr>,
    pub target_table: Option<ObjectName>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ResultSetsSpec {
    Undefined,
    None,
    Definitions(Vec<Vec<(String, SqlType, bool)>>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecStmt {
    /// `EXEC('text')`, which the parser writes as sp_executesql.
    pub dynamic: bool,
    /// `EXEC @name`: the variable gives the name, and `proc_name` only shows it.
    pub name_variable: Option<String>,
    pub proc_name: ObjectName,
    pub return_var: Option<String>,
    pub args: Vec<ExecArg>,
    pub result_sets: Option<ResultSetsSpec>,
    pub at_server: Option<String>,
    /// The user or login that a dynamic batch runs as.
    pub as_user: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecArg {
    pub name: Option<String>,
    pub value: Expr,
    pub is_output: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectAssignStmt {
    pub ctes: Vec<Cte>,
    pub distinct: bool,
    pub top: Option<TopClause>,
    pub assignments: Vec<(String, Expr)>,
    pub from: Vec<TableRef>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub group_by_sets: Option<Vec<Vec<Expr>>>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub offset: Option<Expr>,
    pub fetch: Option<Expr>,
    /// OPTION (MAXRECURSION n), where 0 is no limit.
    pub max_recursion: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinHint {
    Hash,
    Merge,
    Loop,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryHints {
    pub join_hint: Option<JoinHint>,
    pub maxdop: Option<u32>,
    pub force_order: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectStmt {
    pub ctes: Vec<Cte>,
    pub xml_namespaces: Vec<(Option<String>, String)>,
    pub body: SetExpr,
    pub order_by: Vec<OrderByExpr>,
    pub offset: Option<Expr>,
    pub fetch: Option<Expr>,
    pub for_json: Option<ForJsonSpec>,
    pub for_xml: Option<ForXmlSpec>,
    pub max_recursion: Option<u32>,
    pub query_hints: QueryHints,
}

impl SelectStmt {
    /// The query of a view or a table expression. With FOR XML or FOR JSON it
    /// has one row with one column that has no name.
    pub fn into_relation(self) -> Self {
        if self.for_json.is_none() && self.for_xml.is_none() {
            return self;
        }
        Self::simple(vec![SelectItem::Expr { expr: Expr::Subquery(Box::new(self)), alias: None }], Vec::new())
    }

    /// SELECT with no clause but FROM.
    pub(crate) fn simple(projection: Vec<SelectItem>, from: Vec<TableRef>) -> Self {
        Self {
            ctes: Vec::new(),
            xml_namespaces: Vec::new(),
            body: SetExpr::Query(QuerySpec {
                distinct: false,
                top: None,
                projection,
                into: None,
                from,
                where_clause: None,
                group_by: Vec::new(),
                group_by_sets: None,
                group_all: false,
                having: None,
                window_defs: Vec::new(),
            }),
            order_by: Vec::new(),
            offset: None,
            fetch: None,
            for_json: None,
            for_xml: None,
            max_recursion: None,
            query_hints: QueryHints::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForXmlMode {
    Raw(Option<String>),
    Auto,
    Explicit,
    Path(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForXmlSpec {
    pub mode: ForXmlMode,
    pub root: Option<String>,
    pub elements: bool,
    pub elements_xsinil: bool,
    pub type_directive: bool,
    pub binary_base64: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForJsonSpec {
    pub auto_mode: bool,
    pub without_array_wrapper: bool,
    pub include_null_values: bool,
    pub root: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    pub name: String,
    pub columns: Vec<String>,
    pub query: Box<SelectStmt>,
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum SetExpr {
    Query(QuerySpec),
    SetOp {
        op: SetOp,
        all: bool,
        left: Box<SetExpr>,
        right: Box<SetExpr>,
    },
    Parenthesized(Box<SelectStmt>),
}

impl SelectItem {
    /// The type, seed and increment of `IDENTITY(type, seed, increment) AS name`
    /// in SELECT INTO, with the name.
    pub fn new_identity(&self) -> Option<(&SqlType, i64, i64, &str)> {
        let Self::Expr { expr: Expr::FunctionCall { name, args, .. }, alias: Some(alias) } = self else { return None };
        let [FunctionArg::Expr(Expr::Cast { sql_type, .. }), FunctionArg::Expr(Expr::Int(seed)), FunctionArg::Expr(Expr::Int(increment))]
            = args.as_slice() else { return None };
        (name.parts == ["IDENTITY"]).then_some(())?;
        Some((sql_type, seed.parse().ok()?, increment.parse().ok()?, alias))
    }
}

impl SetExpr {
    /// INTO belongs to the entire compound query and is declared by its first SELECT.
    pub fn into_target(&self) -> Option<&ObjectName> {
        let mut current = self;
        loop {
            current = match current {
                Self::Query(q) => return q.into.as_ref(),
                Self::SetOp { left, .. } => left,
                Self::Parenthesized(s) => &s.body,
            };
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOp {
    Union,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateProcedureStmt {
    pub name: ObjectName,
    pub write: ModuleWrite,
    pub execute_as: Option<ExecuteAs>,
    pub params: Vec<ProcParam>,
    pub body: StmtList,
    pub raw_sql: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProcParam {
    pub name: String,
    pub sql_type: SqlType,
    pub default: Option<Expr>,
    pub is_output: bool,
    pub table_type: Option<ObjectName>,
    pub is_readonly: bool,
    pub is_cursor: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateViewStmt {
    pub name: ObjectName,
    pub check_option: bool,
    pub write: ModuleWrite,
    pub columns: Vec<String>,
    pub query: Box<SelectStmt>,
    pub raw_sql: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateFunctionStmt {
    pub name: ObjectName,
    pub write: ModuleWrite,
    pub execute_as: Option<ExecuteAs>,
    pub params: Vec<ProcParam>,
    pub kind: FunctionKind,
    /// RETURNS NULL ON NULL INPUT: a NULL argument gives NULL without a call.
    pub null_on_null_input: bool,
    pub raw_sql: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FunctionKind {
    Scalar {
        return_type: SqlType,
        body: StmtList,
    },
    InlineTable {
        query: Box<SelectStmt>,
    },
    MultiStatementTable {
        return_var: String,
        columns: Vec<ColumnDef>,
        constraints: Vec<TableConstraint>,
        body: StmtList,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum TriggerScope {
    Table(ObjectName),
    Database,
    AllServer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterIndexAction {
    Rebuild,
    Reorganize,
    Disable,
    Set,
}

/// The user that runs a module in place of its caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecuteAs {
    /// The user that created the module.
    Creator,
    Owner,
    User(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTriggerStmt {
    pub name: ObjectName,
    pub write: ModuleWrite,
    pub execute_as: Option<ExecuteAs>,
    pub table: ObjectName,
    pub scope: TriggerScope,
    pub events: Vec<TriggerEvent>,
    pub ddl_events: Vec<String>,
    pub is_instead_of: bool,
    pub body: StmtList,
    pub raw_sql: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEvent {
    Insert,
    Update,
    Delete,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergeStmt {
    pub ctes: Vec<Cte>,
    pub top: Option<TopClause>,
    pub target: ObjectName,
    /// The table hints of the target.
    pub hints: Vec<String>,
    pub target_alias: Option<String>,
    pub source: TableFactor,
    pub on: Expr,
    pub when_clauses: Vec<MergeWhen>,
    pub output: Option<OutputClause>,
    /// OPTION (MAXRECURSION n), where 0 is no limit.
    pub max_recursion: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MergeWhen {
    Matched {
        condition: Option<Expr>,
        action: MergeMatchedAction,
    },
    NotMatchedByTarget {
        condition: Option<Expr>,
        columns: Vec<String>,
        values: Vec<Expr>,
    },
    NotMatchedBySource {
        condition: Option<Expr>,
        action: MergeMatchedAction,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum MergeMatchedAction {
    Update(Vec<(String, Expr)>),
    Delete,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuerySpec {
    pub distinct: bool,
    pub top: Option<TopClause>,
    pub projection: Vec<SelectItem>,
    pub into: Option<ObjectName>,
    pub from: Vec<TableRef>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub group_by_sets: Option<Vec<Vec<Expr>>>,
    /// GROUP BY ALL also returns the groups that WHERE leaves empty.
    pub group_all: bool,
    pub having: Option<Expr>,
    pub window_defs: Vec<NamedWindow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NamedWindow {
    pub name: String,
    pub spec: WindowSpec,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TopClause {
    pub expr: Box<Expr>,
    pub percent: bool,
    pub with_ties: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard,
    QualifiedWildcard(ObjectName),
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableRef {
    pub factor: TableFactor,
    pub joins: Vec<Join>,
}

impl TableRef {
    /// Every relation in order, also inside nested joins.
    pub fn relations(&self) -> Vec<&TableFactor> {
        let mut out = Vec::with_capacity(1 + self.joins.len());
        for factor in std::iter::once(&self.factor).chain(self.joins.iter().map(|j| &j.right)) {
            match factor {
                TableFactor::Nested(inner) => out.extend(inner.relations()),
                other => out.push(other),
            }
        }
        out
    }

    /// Every ON condition, also inside nested joins.
    pub fn conditions(&self) -> Vec<&Expr> {
        let mut out = Vec::new();
        for factor in std::iter::once(&self.factor).chain(self.joins.iter().map(|j| &j.right)) {
            if let TableFactor::Nested(inner) = factor {
                out.extend(inner.conditions());
            }
        }
        out.extend(self.joins.iter().filter_map(|j| j.on.as_ref()));
        out
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableFuncCol {
    pub name: String,
    pub sql_type: SqlType,
    /// `sysname` is a type without NULL.
    pub nullable: bool,
    pub collation: Option<String>,
    pub path: Option<String>,
    pub as_json: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SystemTimeClause {
    AsOf(Expr),
    FromTo(Expr, Expr),
    Between(Expr, Expr),
    ContainedIn(Expr, Expr),
    All,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableSample {
    pub expr: Expr,
    pub is_percent: bool,
    pub repeatable: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableFactor {
    /// A join in parentheses, or one that comes before the ON of an outer join.
    Nested(Box<TableRef>),
    Table {
        name: ObjectName,
        system_time: Option<SystemTimeClause>,
        tablesample: Option<Box<TableSample>>,
        hints: Vec<String>,
        alias: Option<String>,
    },
    Derived {
        query: Box<SelectStmt>,
        alias: String,
        columns: Vec<String>,
    },
    Values {
        rows: Vec<Vec<Expr>>,
        alias: String,
        columns: Vec<String>,
    },
    TableFunction {
        name: ObjectName,
        args: Vec<Expr>,
        with_schema: Vec<TableFuncCol>,
        alias: Option<String>,
    },
    XmlNodes {
        source: Expr,
        xpath: Expr,
        alias: String,
        col_alias: String,
    },
    Pivot {
        source: Box<TableFactor>,
        agg_func: String,
        agg_col: Expr,
        for_col: Expr,
        in_values: Vec<String>,
        alias: Option<String>,
    },
    Unpivot {
        source: Box<TableFactor>,
        val_col: String,
        for_col: String,
        in_cols: Vec<String>,
        alias: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    pub join_type: JoinType,
    pub hint: Option<JoinHint>,
    pub right: TableFactor,
    pub on: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    Cross,
    CrossApply,
    OuterApply,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderByExpr {
    pub expr: Expr,
    pub asc: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutputClause {
    pub items: Vec<SelectItem>,
    pub into_table: Option<(ObjectName, Vec<String>)>,
    /// The list for the client in a second clause, after one with INTO.
    pub client: Vec<SelectItem>,
}

/// A write in the FROM clause of INSERT ... SELECT. The query reads its OUTPUT
/// rows from a table with the name `NestedWrite::TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct NestedWrite {
    pub stmt: Stmt,
    pub alias: String,
    pub columns: Vec<String>,
}

impl NestedWrite {
    pub const TABLE: &str = "#__pql_written";
}

#[derive(Debug, Clone, PartialEq)]
pub struct InsertStmt {
    pub table: ObjectName,
    /// The table hints of the target.
    pub hints: Vec<String>,
    /// Only when the target is one of them.
    pub ctes: Vec<Cte>,
    pub top: Option<TopClause>,
    pub columns: Vec<String>,
    pub output: Option<OutputClause>,
    pub source: InsertSource,
    pub written: Option<Box<NestedWrite>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Select(Box<SelectStmt>),
    Exec(ExecStmt),
    DefaultValues,
}

/// The name that the parser gives `{fn CONCAT(a, b)}`, which joins text only.
pub const ODBC_CONCAT: &str = "{fn CONCAT}";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurableClass {
    Database,
    Object,
    Schema,
    Type,
    User,
    Role,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermKind {
    Grant,
    Deny,
    Revoke,
}

/// `@name = value` or `@name = column = value` in the SET list of an UPDATE.
#[derive(Debug, Clone, PartialEq)]
pub struct VarAssignment {
    pub name: String,
    /// The column that receives the same value. It is also in `assignments`.
    pub column: Option<String>,
    /// A qualified column is an error at execution.
    pub prefix: Option<String>,
    pub value: Expr,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateStmt {
    pub ctes: Vec<Cte>,
    pub top: Option<TopClause>,
    pub target: ObjectName,
    /// The table hints of the target.
    pub hints: Vec<String>,
    pub alias: Option<String>,
    pub assignments: Vec<(String, Expr)>,
    pub var_assignments: Vec<VarAssignment>,
    pub xml_modifies: Vec<(String, String)>,
    /// The first column of SET that has the name of another table.
    pub unbound_column: Option<String>,
    pub output: Option<OutputClause>,
    pub from: Vec<TableRef>,
    pub where_clause: Option<Expr>,
    /// OPTION (MAXRECURSION n), where 0 is no limit.
    pub max_recursion: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeleteStmt {
    pub ctes: Vec<Cte>,
    pub top: Option<TopClause>,
    pub target: ObjectName,
    /// The table hints of the target.
    pub hints: Vec<String>,
    pub alias: Option<String>,
    pub output: Option<OutputClause>,
    pub from: Vec<TableRef>,
    pub where_clause: Option<Expr>,
    /// OPTION (MAXRECURSION n), where 0 is no limit.
    pub max_recursion: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableStmt {
    pub name: ObjectName,
    pub columns: Vec<ColumnDef>,
    pub constraints: Vec<TableConstraint>,
    pub period_system_time: Option<(String, String)>,
    pub system_versioning: bool,
    pub history_table: Option<ObjectName>,
    pub filegroup: Option<String>,
    /// TEXTIMAGE_ON is only for a table with large values.
    pub text_place: bool,
    /// The partition scheme and column that spread the rows.
    pub partitioned_on: Option<DataSpace>,
}

/// The place of a table or an index: a filegroup, or a partition scheme with
/// the column that chooses the partition.
#[derive(Debug, Clone, PartialEq)]
pub struct DataSpace {
    pub name: String,
    pub column: Option<String>,
}

/// The partitions from the first expression to the second one.
pub type PartitionRange = (Expr, Option<Expr>);

#[derive(Debug, Clone, PartialEq)]
pub struct DefaultMetadata {
    pub with_values: bool,
    pub repeated: bool,
    pub name: Option<String>,
    pub definition: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub sql_type: SqlType,
    pub nullable: Option<bool>,
    pub identity: Option<(i64, i64)>,
    pub default: Option<Expr>,
    pub default_metadata: Option<Box<DefaultMetadata>>,
    pub is_primary_key: bool,
    pub duplicate_primary_key: bool,
    pub is_unique: bool,
    pub references: Option<ForeignKeyRef>,
    pub collation: Option<String>,
    pub computed_expr: Option<Expr>,
    /// Original expression tokens, excluding AS and PERSISTED.
    pub computed_definition: Option<String>,
    pub persisted: bool,
    pub check_expr: Option<Expr>,
    pub is_row_start: bool,
    pub is_row_end: bool,
    pub is_hidden: bool,
    pub is_rowguid: bool,
    pub is_sparse: bool,
    /// The alias type of a column that SELECT INTO copies.
    pub user_type: Option<i32>,
    pub masking_function: Option<String>,
    pub encrypted_with: Option<(String, String, String)>,
    pub fk_constraint_name: Option<String>,
    pub check_constraint_name: Option<String>,
    pub pk_clustered: Option<bool>,
    pub uq_clustered: bool,
    pub pk_constraint_name: Option<String>,
    pub uq_constraint_name: Option<String>,
    /// An INSERT skips the rows that repeat the key of this column.
    pub ignore_dup_key: bool,
    pub pk_data_space: Option<DataSpace>,
    pub uq_data_space: Option<DataSpace>,
}

impl ColumnDef {
    /// A column without any property.
    pub fn new(name: String, sql_type: SqlType) -> Self {
        Self {
            name,
            sql_type,
            nullable: None,
            identity: None,
            default: None,
            is_primary_key: false,
            duplicate_primary_key: false,
            is_unique: false,
            references: None,
            collation: None,
            computed_expr: None,
            default_metadata: None,
            computed_definition: None,
            persisted: false,
            check_expr: None,
            is_row_start: false,
            is_row_end: false,
            is_hidden: false,
            is_rowguid: false,
            is_sparse: false,
            user_type: None,
            masking_function: None,
            encrypted_with: None,
            fk_constraint_name: None,
            check_constraint_name: None,
            pk_clustered: None,
            uq_clustered: false,
            pk_constraint_name: None,
            uq_constraint_name: None,
            ignore_dup_key: false,
            pk_data_space: None,
            uq_data_space: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ForeignKeyRef {
    pub table: ObjectName,
    pub columns: Vec<String>,
    pub on_delete: Option<ReferentialAction>,
    pub on_update: Option<ReferentialAction>,
    /// The column declares more than one foreign key.
    pub repeated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferentialAction {
    Cascade,
    SetNull,
    SetDefault,
    NoAction,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableConstraint {
    PrimaryKey {
        name: Option<String>,
        columns: Vec<String>,
        clustered: Option<bool>,
        descending: Vec<bool>,
        ignore_dup_key: bool,
        data_space: Option<DataSpace>,
    },
    Unique {
        name: Option<String>,
        columns: Vec<String>,
        clustered: Option<bool>,
        descending: Vec<bool>,
        ignore_dup_key: bool,
        data_space: Option<DataSpace>,
    },
    ForeignKey {
        name: Option<String>,
        columns: Vec<String>,
        references: ForeignKeyRef,
    },
    Check {
        name: Option<String>,
        expr: Expr,
    },
    Default {
        name: Option<String>,
        definition: String,
        column: String,
        expr: Expr,
    },
    /// An index that the table declares together with its columns.
    Index(Box<InlineIndex>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct InlineIndex {
    /// Its table is empty. Only the declaration around it knows the name.
    pub index: CreateIndexStmt,
    /// The column whose definition contains the index.
    pub column: Option<String>,
    /// The filter as the client wrote it.
    pub filter: Option<String>,
}

impl InlineIndex {
    pub fn on(&self, table: ObjectName) -> CreateIndexStmt {
        CreateIndexStmt { table, ..self.index.clone() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlterTableStmt {
    pub name: ObjectName,
    pub actions: Vec<AlterTableAction>,
    /// The statement as it is written.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterTableAction {
    AddColumn(ColumnDef),
    AlterColumn(ColumnDef),
    DropColumn { name: String, if_exists: bool },
    AddConstraint(TableConstraint),
    DropConstraint { name: String, if_exists: bool },
    SetSystemVersioning {
        enabled: bool,
        history_table: Option<ObjectName>,
        consistency_check: bool,
    },
    AddPeriod { start: String, end: String },
    DropPeriod,
    /// REBUILD, whose options only change the storage of the server.
    Rebuild { partition: Option<Expr> },
    /// SWITCH moves the rows of one partition to another table.
    SwitchPartition { source: Option<Expr>, target: ObjectName, target_partition: Option<Expr> },
    SetColumnHidden { column: String, hidden: bool },
    SetColumnRowGuid { column: String, on: bool },
    SetColumnSparse { column: String, on: bool },
    AlterColumnMask {
        column: String,
        masking_function: Option<String>,
    },
    EnableChangeTracking {
        track_columns_updated: bool,
    },
    DisableChangeTracking,
    ToggleConstraint {
        with_check: Option<bool>,
        enable: bool,
        constraint: Option<String>,
    },
    AddConstraintWithCheck {
        constraint: TableConstraint,
        with_check: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndexStmt {
    pub clustered: bool,
    pub name: String,
    pub table: ObjectName,
    pub unique: bool,
    pub columns: Vec<OrderByExpr>,
    pub included_columns: Vec<String>,
    pub where_clause: Option<Expr>,
    pub ignore_dup_key: bool,
    pub data_space: Option<DataSpace>,
    pub kind: IndexKind,
    /// The index replaces the one that has its name.
    pub drop_existing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexKind {
    /// A B-tree of rows.
    Rows,
    Columnstore,
    PrimaryXml,
    SecondaryXml { using: String, purpose: XmlIndexPurpose },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XmlIndexPurpose {
    Path,
    Value,
    Property,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Null,
    Bool(bool),
    Int(String),
    Float(String),
    /// A literal with a currency symbol. The scale is always four.
    Money(pockettsql_types::SqlDecimal),
    String { value: String, is_unicode: bool },
    Binary(Vec<u8>),
    Var(String),
    SysVar(String),
    Ident(String),
    QuotedIdent(String),
    CompoundIdent(Vec<String>),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    BinaryOp {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    IsDistinctFrom {
        left: Box<Expr>,
        right: Box<Expr>,
        negated: bool,
    },
    JsonObject {
        pairs: Vec<(Expr, Expr)>,
        absent_on_null: bool,
    },
    JsonArray {
        items: Vec<Expr>,
        absent_on_null: bool,
    },
    JsonObjectAgg {
        key: Box<Expr>,
        value: Box<Expr>,
        absent_on_null: bool,
    },
    JsonArrayAgg {
        value: Box<Expr>,
        order_by: Vec<OrderByExpr>,
        absent_on_null: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<SelectStmt>,
        negated: bool,
    },
    QuantifiedCompare {
        left: Box<Expr>,
        op: BinaryOp,
        quantifier: Quantifier,
        subquery: Box<SelectStmt>,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        escape: Option<Box<Expr>>,
        negated: bool,
    },
    Exists {
        subquery: Box<SelectStmt>,
        negated: bool,
    },
    Subquery(Box<SelectStmt>),
    Case {
        operand: Option<Box<Expr>>,
        when_clauses: Vec<(Expr, Expr)>,
        else_clause: Option<Box<Expr>>,
    },
    Cast {
        expr: Box<Expr>,
        sql_type: SqlType,
        is_try: bool,
    },
    Convert {
        sql_type: SqlType,
        expr: Box<Expr>,
        style: Option<Box<Expr>>,
        is_try: bool,
    },
    FunctionCall {
        name: ObjectName,
        distinct: bool,
        args: Vec<FunctionArg>,
        within_group: Option<Vec<OrderByExpr>>,
        over: Option<WindowSpec>,
        ignore_nulls: bool,
    },
    MethodCall {
        /// False for a property, which has no parentheses.
        call: bool,
        target: Box<Expr>,
        method: String,
        args: Vec<Expr>,
    },
    StaticMethodCall {
        type_name: String,
        method: String,
        args: Vec<Expr>,
    },
    Collate {
        expr: Box<Expr>,
        collation: String,
    },
    AtTimeZone {
        expr: Box<Expr>,
        tz: Box<Expr>,
    },
    DollarAction,
    Default,
    /// `WHERE CURRENT OF` in an UPDATE or a DELETE.
    CurrentOf {
        cursor: String,
        is_global: bool,
        is_var: bool,
    },
    NextValueFor {
        name: ObjectName,
        over: Option<WindowSpec>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum FunctionArg {
    Star,
    Expr(Expr),
}

/// CACHE without a size leaves the size to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequenceCache {
    Default,
    Size(i64),
    Off,
}

impl SequenceCache {
    pub fn size(self) -> Option<i64> {
        match self {
            Self::Size(size) => Some(size),
            Self::Default | Self::Off => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowSpec {
    pub window_ref: Option<String>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub frame: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quantifier {
    All,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Plus,
    Minus,
    Not,
    BitNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
    BitAnd,
    BitOr,
    BitXor,
    Eq,
    Neq,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}
