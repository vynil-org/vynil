use crate::linting::{LintConfig, LintFinding, LintLevel, parse_inline_disables};
use common::{
    rhaihandler::{AST, ASTNode, Engine, Expr, ParseError, Stmt},
    vynilpackage::{VynilPackageSource, VynilPackageType},
};
use rhai::{FnCallExpr, OptimizationLevel, Position};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

/// `(ligne, colonne)` 1-based (en caractères) d'un point du source vérifiée ;
/// chaque composante vaut `None` quand la position Rhai ne la porte pas.
type LineColumn = (Option<usize>, Option<usize>);

const ENTRY_POINT_PATTERNS: &[&str] = &["install.rhai", "delete.rhai", "reconfigure.rhai"];

// (plural, singular) pairs — k8s_resource must be called with the singular kind
const K8S_RESOURCE_PLURAL_KINDS: &[(&str, &str)] = &[
    ("Deployments", "Deployment"),
    ("Endpoints", "Endpoint"),
    ("Issuers", "Issuer"),
    ("Namespaces", "Namespace"),
    ("Nodes", "Node"),
    ("Secrets", "Secret"),
    ("Services", "Service"),
    ("TenantInstances", "TenantInstance"),
];

const ENTRY_POINT_FUNCTIONS: &[&str] = &["run", "template", "new", "main"];

const FULL_ONLY_FUNCTIONS: &[&str] = &[
    "http_get",
    "http_post",
    "http_put",
    "http_delete",
    "http_patch",
    "get_service_instance",
    "list_service_instances",
    "get_system_instance",
    "list_system_instances",
    "get_tenant_instance",
    "list_tenant_instances",
    "get_jukebox",
    "list_jukeboxes",
    "k8s_resource",
    "k8s_raw",
    "k8s_workload",
];

pub struct RhaiChecker<'a> {
    pkg: &'a VynilPackageSource,
    config: &'a LintConfig,
    resolver_paths: Vec<PathBuf>,
    entry_scripts: HashSet<PathBuf>,
    imported_scripts: HashSet<String>,
    scripts_with_entry_points: HashSet<String>,
    // (nom, fichier, position `(ligne, colonne)` du mot-clé `fn` — position du
    // bloc de corps en repli), ordre de déclaration.
    defined_functions: Vec<(String, PathBuf, LineColumn)>,
    called_functions: HashSet<String>,
}

impl<'a> RhaiChecker<'a> {
    pub fn new(
        package_dir: &'a Path,
        config_dir: &'a Path,
        script_dir: Option<&Path>,
        pkg: &'a VynilPackageSource,
        config: &'a LintConfig,
    ) -> Self {
        let mut resolver_paths = vec![package_dir.join("scripts")];
        resolver_paths.push(config_dir.to_path_buf());
        if let Some(dir) = script_dir {
            resolver_paths.push(dir.join("lib"));
            let type_subdir = match pkg.metadata.usage {
                VynilPackageType::Tenant => "tenant",
                VynilPackageType::Service => "service",
                VynilPackageType::System => "system",
            };
            resolver_paths.push(dir.join(type_subdir));
        }

        let mut entry_scripts = HashSet::new();
        let package_scripts_dir = package_dir.join("scripts");
        if package_scripts_dir.is_dir()
            && let Ok(entries) = std::fs::read_dir(&package_scripts_dir)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "rhai")
                    && let Some(name) = path.file_name().and_then(|n| n.to_str())
                {
                    let is_entry_point = ENTRY_POINT_PATTERNS.contains(&name) || name.starts_with("context_");
                    if !is_entry_point {
                        // Chemin relatif à la racine du paquet (`scripts/{nom}.rhai`) :
                        // c'est ce chemin que voient les globs de config, les directives
                        // et @prefix_files — pas le chemin joint absolus du scan disque.
                        entry_scripts.insert(PathBuf::from("scripts").join(name));
                    }
                }
            }
        }

        RhaiChecker {
            pkg,
            config,
            resolver_paths,
            entry_scripts,
            imported_scripts: HashSet::new(),
            scripts_with_entry_points: HashSet::new(),
            defined_functions: Vec::new(),
            called_functions: HashSet::new(),
        }
    }

    pub fn check_file(&mut self, file: &Path, source: &str) -> Vec<LintFinding> {
        let mut findings = Vec::new();

        let mut engine = Engine::new();
        engine.set_max_expr_depths(128, 64);
        engine.set_optimization_level(OptimizationLevel::None);
        match engine.compile(source) {
            Ok(ast) => {
                let import_findings = self.check_imports(&ast, file);
                findings.extend(import_findings);

                let dead_code_findings = check_dead_code(&ast, file);
                findings.extend(dead_code_findings);

                let inline_disables = parse_inline_disables(source);

                let var_findings = check_unused_variables(&ast, file, &inline_disables);
                findings.extend(var_findings);

                let param_findings =
                    check_unused_parameters(&ast, file, source, self.config, &inline_disables);
                findings.extend(param_findings);

                let empty_catch_findings = check_empty_catch(&ast, file, &inline_disables);
                findings.extend(empty_catch_findings);

                let undef_findings = check_undefined_variables(&ast, file, self.config, &inline_disables);
                findings.extend(undef_findings);

                // Track scripts that define entry-point functions (lifecycle hooks)
                let has_entry_point = ast
                    .iter_fn_def()
                    .any(|f| ENTRY_POINT_FUNCTIONS.contains(&f.name.as_str()));
                if has_entry_point && let Some(stem) = file.file_stem().and_then(|s| s.to_str()) {
                    self.scripts_with_entry_points.insert(stem.to_string());
                }

                let api_mode_findings = check_wrong_api_mode(file, &ast);
                findings.extend(api_mode_findings);

                let pkg_type_findings = check_wrong_package_type(&ast, file, self.pkg);
                findings.extend(pkg_type_findings);

                let plural_findings = check_k8s_resource_plural(&ast, file, self.config, &inline_disables);
                findings.extend(plural_findings);

                let module_findings = check_prefer_module(&ast, file, self.config, &inline_disables);
                findings.extend(module_findings);

                let context_findings = check_context_hook_no_return(&ast, file);
                findings.extend(context_findings);

                self.accumulate_functions(&ast, file, source);
            }
            Err(e) => {
                if let Some(level) =
                    self.config
                        .resolve_level("rhai/syntax", file, LintLevel::Error, &HashSet::new())
                {
                    let (line, column) = extract_position(&e);
                    findings.push(LintFinding {
                        rule: "rhai/syntax".to_string(),
                        level,
                        file: file.to_path_buf(),
                        line,
                        column,
                        message: format!("Syntax error: {e}"),
                    });
                }
            }
        }

        findings
    }

    fn check_imports(&mut self, ast: &AST, file: &Path) -> Vec<LintFinding> {
        let mut findings = Vec::new();

        ast.walk(&mut |nodes: &[ASTNode]| {
            if let Some(node) = nodes.last()
                && let ASTNode::Stmt(stmt) = node
                && let Stmt::Import(import_data, pos) = stmt
            {
                let (path_expr, _alias) = &**import_data;
                if let Expr::StringConstant(module_name, _) = path_expr {
                    self.imported_scripts.insert(module_name.to_string());
                    if !self.resolve_import(module_name)
                        && let Some(level) = self.config.resolve_level(
                            "rhai/unresolved-import",
                            file,
                            LintLevel::Error,
                            &HashSet::new(),
                        )
                    {
                        let (line, column) = line_and_column(*pos);
                        findings.push(LintFinding {
                            rule: "rhai/unresolved-import".to_string(),
                            level,
                            file: file.to_path_buf(),
                            line,
                            column,
                            message: format!("Cannot resolve import \"{module_name}\""),
                        });
                    }
                }
            }
            true
        });

        findings
    }

    fn resolve_import(&self, module_name: &str) -> bool {
        let module_file = format!("{module_name}.rhai");
        for resolver_path in &self.resolver_paths {
            let full_path = resolver_path.join(&module_file);
            if full_path.exists() {
                return true;
            }
        }
        self.is_declared_export_key(module_name)
    }

    /// `import "<clé>"` d'une clé déclarée en `system_service` ou
    /// `tenant_service` par le paquet (#361-T5) : résolu sans sonder
    /// `exports::imports_dir()/<clé>.rhai`, présent ou non.
    fn is_declared_export_key(&self, key: &str) -> bool {
        common::exports::declared_services(
            &self.pkg.requirements,
            self.pkg.recommandations.as_deref().unwrap_or(&[]),
        )
        .iter()
        .any(|d| d.key == key)
    }

    fn accumulate_functions(&mut self, ast: &AST, file: &Path, source: &str) {
        for fn_def in ast.iter_fn_def() {
            let name = fn_def.name.to_string();
            if !name.starts_with("anon$") {
                let position = fn_keyword_position(source, &name, fn_def.body.position());
                self.defined_functions.push((name, file.to_path_buf(), position));
            }
        }

        ast.walk(&mut |nodes: &[ASTNode]| {
            if let Some(node) = nodes.last()
                && let ASTNode::Expr(expr) = node
            {
                if let Expr::FnCall(fn_call, _) = expr {
                    self.called_functions.insert(fn_call.name.to_string());
                } else if let Expr::MethodCall(fn_call, _) = expr {
                    self.called_functions.insert(fn_call.name.to_string());
                }
            }
            true
        });
    }

    pub fn finalize(&self) -> Vec<LintFinding> {
        let mut findings = Vec::new();

        // Check unused-script: skip scripts that define entry-point functions (lifecycle hooks)
        for script_path in &self.entry_scripts {
            if let Some(file_stem) = script_path.file_stem().and_then(|s| s.to_str())
                && !self.imported_scripts.contains(file_stem)
                && !self.scripts_with_entry_points.contains(file_stem)
                && let Some(level) = self.config.resolve_level(
                    "rhai/unused-script",
                    script_path,
                    LintLevel::Warn,
                    &HashSet::new(),
                )
            {
                findings.push(LintFinding {
                    rule: "rhai/unused-script".to_string(),
                    level,
                    file: script_path.clone(),
                    line: None,
                    column: None,
                    message: format!("Script `{file_stem}` defined but never imported"),
                });
            }
        }

        // Check unused-function
        for (func_name, func_file, func_position) in &self.defined_functions {
            if !self.called_functions.contains(func_name)
                && !ENTRY_POINT_FUNCTIONS.contains(&func_name.as_str())
                && let Some(level) = self.config.resolve_level(
                    "rhai/unused-function",
                    func_file,
                    LintLevel::Warn,
                    &HashSet::new(),
                )
            {
                let (line, column) = *func_position;
                findings.push(LintFinding {
                    rule: "rhai/unused-function".to_string(),
                    level,
                    file: func_file.clone(),
                    line,
                    column,
                    message: format!("Function `{func_name}` defined but never called"),
                });
            }
        }

        findings
    }
}

/// Recursively collects variable names used in an expression.
/// Unlike `ast.walk()`, this correctly descends into method call arguments
/// (rhai 1.20.0 `ast.walk()` skips them).
fn collect_used_vars_expr(expr: &Expr, vars: &mut HashMap<String, Position>) {
    match expr {
        Expr::Variable(var_data, _, pos) => {
            let (_, name, _, _) = &**var_data;
            // La première référence gagne : c'est elle que porte le finding.
            vars.entry(name.to_string()).or_insert(*pos);
        }
        Expr::Dot(data, _, _) | Expr::Index(data, _, _) => {
            collect_used_vars_expr(&data.lhs, vars);
            collect_used_vars_expr(&data.rhs, vars);
        }
        Expr::FnCall(fn_call, _) | Expr::MethodCall(fn_call, _) => {
            for arg in &fn_call.args {
                collect_used_vars_expr(arg, vars);
            }
        }
        Expr::Array(items, _) => {
            for item in items {
                collect_used_vars_expr(item, vars);
            }
        }
        Expr::Map(pairs, _) => {
            for (_, val) in &pairs.0 {
                collect_used_vars_expr(val, vars);
            }
        }
        Expr::InterpolatedString(parts, _) => {
            for part in parts {
                collect_used_vars_expr(part, vars);
            }
        }
        Expr::And(data, _) | Expr::Or(data, _) | Expr::Coalesce(data, _) => {
            if let Some(left) = data.first() {
                collect_used_vars_expr(left, vars);
            }
            if let Some(right) = data.get(1) {
                collect_used_vars_expr(right, vars);
            }
        }
        // `if`/`while`/etc. used as expressions are wrapped in Expr::Stmt
        Expr::Stmt(block) => {
            collect_used_vars_stmts(block.statements(), vars);
        }
        _ => {}
    }
}

fn collect_used_vars_stmts(stmts: &[Stmt], vars: &mut HashMap<String, Position>) {
    for stmt in stmts {
        collect_used_vars_stmt(stmt, vars);
    }
}

fn collect_used_vars_stmt(stmt: &Stmt, vars: &mut HashMap<String, Position>) {
    match stmt {
        Stmt::Var(var_data, _, _) => {
            let (_, init, _) = &**var_data;
            collect_used_vars_expr(init, vars);
        }
        Stmt::Expr(expr) => collect_used_vars_expr(expr, vars),
        Stmt::Return(Some(e), ..) => {
            collect_used_vars_expr(e, vars);
        }
        Stmt::If(data, _) => {
            collect_used_vars_expr(&data.expr, vars);
            collect_used_vars_stmts(data.body.statements(), vars);
            collect_used_vars_stmts(data.branch.statements(), vars);
        }
        Stmt::While(data, _) | Stmt::Do(data, ..) => {
            collect_used_vars_expr(&data.expr, vars);
            collect_used_vars_stmts(data.body.statements(), vars);
        }
        Stmt::For(data, _) => {
            collect_used_vars_expr(&data.2.expr, vars);
            collect_used_vars_stmts(data.2.body.statements(), vars);
        }
        Stmt::Block(block) => collect_used_vars_stmts(block.statements(), vars),
        Stmt::TryCatch(data, _) => {
            collect_used_vars_stmts(data.body.statements(), vars);
            collect_used_vars_stmts(data.branch.statements(), vars);
        }
        Stmt::Assignment(data) => {
            collect_used_vars_expr(&data.1.lhs, vars);
            collect_used_vars_expr(&data.1.rhs, vars);
        }
        // Top-level operator expressions (e.g. `a >= b`) are Stmt::FnCall, not Stmt::Expr
        Stmt::FnCall(fn_call, _) => {
            for arg in &fn_call.args {
                collect_used_vars_expr(arg, vars);
            }
        }
        _ => {}
    }
}

/// Scope-aware shadowing check: walks statements maintaining a scope stack.
/// Only flags shadowing when a name is already declared in the current scope chain,
/// preventing false positives for sibling scopes (e.g. two try blocks).
fn check_shadowing_scoped(
    stmts: &[Stmt],
    file: &Path,
    scope_stack: &mut Vec<HashSet<String>>,
    findings: &mut Vec<LintFinding>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Var(var_data, _, pos) => {
                let (ident, _, _) = &**var_data;
                let name = ident.name.to_string();
                if !name.starts_with('_') {
                    if scope_stack.iter().any(|s| s.contains(&name)) {
                        let (line, column) = line_and_column(*pos);
                        findings.push(LintFinding {
                            rule: "rhai/shadowed-variable".to_string(),
                            level: LintLevel::Warn,
                            file: file.to_path_buf(),
                            line,
                            column,
                            message: format!("Variable `{name}` shadows a previous declaration"),
                        });
                    }
                    if let Some(scope) = scope_stack.last_mut() {
                        scope.insert(name);
                    }
                }
            }
            Stmt::Block(block) => {
                scope_stack.push(HashSet::new());
                check_shadowing_scoped(block.statements(), file, scope_stack, findings);
                scope_stack.pop();
            }
            Stmt::If(data, _) | Stmt::TryCatch(data, _) => {
                scope_stack.push(HashSet::new());
                check_shadowing_scoped(data.body.statements(), file, scope_stack, findings);
                scope_stack.pop();
                scope_stack.push(HashSet::new());
                check_shadowing_scoped(data.branch.statements(), file, scope_stack, findings);
                scope_stack.pop();
            }
            Stmt::While(data, _) | Stmt::Do(data, ..) => {
                scope_stack.push(HashSet::new());
                check_shadowing_scoped(data.body.statements(), file, scope_stack, findings);
                scope_stack.pop();
            }
            Stmt::For(data, _) => {
                scope_stack.push(HashSet::new());
                if let Some(top) = scope_stack.last_mut() {
                    top.insert(data.0.name.to_string());
                }
                check_shadowing_scoped(data.2.body.statements(), file, scope_stack, findings);
                scope_stack.pop();
            }
            _ => {}
        }
    }
}

fn check_dead_code(ast: &AST, file: &Path) -> Vec<LintFinding> {
    let mut findings = Vec::new();
    check_statements_for_dead_code(ast.statements(), file, &mut findings);
    findings
}

fn check_statements_for_dead_code(statements: &[Stmt], file: &Path, findings: &mut Vec<LintFinding>) {
    for (idx, stmt) in statements.iter().enumerate() {
        if matches!(stmt, Stmt::Return(..) | Stmt::BreakLoop(..)) {
            for dead_stmt in statements.iter().skip(idx.saturating_add(1)) {
                let (line, column) = line_and_column(stmt_start_position(dead_stmt));
                findings.push(LintFinding {
                    rule: "rhai/dead-code".to_string(),
                    level: LintLevel::Warn,
                    file: file.to_path_buf(),
                    line,
                    column,
                    message: "Unreachable code after return or break".to_string(),
                });
            }
            break;
        }

        match stmt {
            Stmt::Block(block) => {
                check_statements_for_dead_code(block.statements(), file, findings);
            }
            Stmt::If(flow_control, ..) | Stmt::TryCatch(flow_control, ..) => {
                check_statements_for_dead_code(flow_control.body.statements(), file, findings);
                check_statements_for_dead_code(flow_control.branch.statements(), file, findings);
            }
            Stmt::While(flow_control, ..) | Stmt::Do(flow_control, ..) => {
                check_statements_for_dead_code(flow_control.body.statements(), file, findings);
            }
            Stmt::For(data, ..) => {
                check_statements_for_dead_code(data.2.body.statements(), file, findings);
            }
            _ => {}
        }
    }
}

/// Position de début d'une expression : pour un appel — opérateur binaire ou
/// unaire compris, dont rhai stocke la position de l'OPÉRATEUR, qui se situe
/// entre les opérandes pour un binaire — la plus petite position entre l'appel
/// et son premier argument (récursivement) ; `Dot`/`Index` descendent vers
/// leur opérande gauche et `And`/`Or`/`Coalesce` vers leur premier opérande,
/// en récursant, pour ne jamais reprendre la position brute d'un appel ou
/// d'un opérande imbriqué (rhai ne descend lui-même que d'un niveau) ; sinon
/// `Expr::start_position`.
fn expr_start_position(expr: &Expr) -> Position {
    match expr {
        Expr::FnCall(f, pos) => fn_call_start_position(f, *pos),
        Expr::Dot(x, ..) | Expr::Index(x, ..) => expr_start_position(&x.lhs),
        Expr::And(x, ..) | Expr::Or(x, ..) | Expr::Coalesce(x, ..) => {
            x.first().map_or(Position::NONE, expr_start_position)
        }
        other => other.start_position(),
    }
}

/// Plus petite position entre un appel et TOUS ses arguments : rhai compile
/// `y in a` en `contains(a, y)`, donc l'opérande gauche n'est pas le premier
/// argument — le minimum porte sur chacun d'eux. Pour un appel qualifié
/// (`m::f`), la position de l'espace de noms compte aussi ; un appel nu a un
/// espace de noms vide dont `position()` panique, d'où le garde `is_empty()`,
/// et `Position::NONE` se compare plus petite que tout, donc est exclue.
fn fn_call_start_position(f: &FnCallExpr, pos: Position) -> Position {
    let mut start = pos;
    for arg in &f.args {
        start = start.min(expr_start_position(arg));
    }
    if !f.namespace.is_empty() {
        let namespace_pos = f.namespace.position();
        if namespace_pos != Position::NONE {
            start = start.min(namespace_pos);
        }
    }
    start
}

/// Position de début d'une instruction : lhs pour une affectation (`y = 2;`
/// et `y += 1;` pointent sinon l'opérateur), début de l'expression pour
/// `Stmt::Expr`/`Stmt::FnCall`, position propre pour le reste (`let`, blocs…).
fn stmt_start_position(stmt: &Stmt) -> Position {
    match stmt {
        Stmt::Assignment(data) => expr_start_position(&data.1.lhs),
        Stmt::Expr(expr) => expr_start_position(expr),
        Stmt::FnCall(f, pos) => fn_call_start_position(f, *pos),
        other => other.position(),
    }
}

fn collect_declared_vars_stmts(stmts: &[Stmt], declared: &mut HashSet<String>) {
    for stmt in stmts {
        collect_declared_vars_stmt(stmt, declared);
    }
}

fn collect_declared_vars_stmt(stmt: &Stmt, declared: &mut HashSet<String>) {
    match stmt {
        Stmt::Var(var_data, _, _) => {
            let (ident, _, _) = &**var_data;
            declared.insert(ident.name.to_string());
        }
        Stmt::Block(block) => collect_declared_vars_stmts(block.statements(), declared),
        Stmt::If(data, _) => {
            collect_declared_vars_stmts(data.body.statements(), declared);
            collect_declared_vars_stmts(data.branch.statements(), declared);
        }
        Stmt::While(data, _) | Stmt::Do(data, ..) => {
            collect_declared_vars_stmts(data.body.statements(), declared);
        }
        Stmt::For(data, _) => {
            declared.insert(data.0.name.to_string());
            collect_declared_vars_stmts(data.2.body.statements(), declared);
        }
        Stmt::TryCatch(data, _) => {
            // Catch variable (e.g. `e` in `catch(e)`) is bound in the catch block
            if let Expr::Variable(var_data, _, _) = &data.expr {
                let (_, name, _, _) = &**var_data;
                declared.insert(name.to_string());
            }
            collect_declared_vars_stmts(data.body.statements(), declared);
            collect_declared_vars_stmts(data.branch.statements(), declared);
        }
        _ => {}
    }
}

fn check_undefined_variables(
    ast: &AST,
    file: &Path,
    config: &LintConfig,
    inline_disables: &HashMap<usize, HashSet<String>>,
) -> Vec<LintFinding> {
    let mut findings = Vec::new();

    let file_disabled: HashSet<String> = inline_disables
        .values()
        .flat_map(|rules| rules.iter().cloned())
        .collect();

    for fn_def in ast.iter_fn_def() {
        if fn_def.name.starts_with("anon$") {
            continue;
        }

        let mut known: HashSet<String> = fn_def
            .params
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        collect_declared_vars_stmts(fn_def.body.statements(), &mut known);

        let mut refs: HashMap<String, Position> = HashMap::new();
        collect_used_vars_stmts(fn_def.body.statements(), &mut refs);

        let mut flagged: Vec<(String, Position)> = refs
            .into_iter()
            .filter(|(name, _)| !known.contains(name) && !name.starts_with('_'))
            .collect();
        flagged.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, pos) in flagged {
            if let Some(level) =
                config.resolve_level("rhai/undefined-variable", file, LintLevel::Error, &file_disabled)
            {
                let (line, column) = line_and_column(pos);
                findings.push(LintFinding {
                    rule: "rhai/undefined-variable".to_string(),
                    level,
                    file: file.to_path_buf(),
                    line,
                    column,
                    message: format!("Variable `{name}` is used but never declared"),
                });
            }
        }
    }

    findings
}

fn check_empty_catch(
    ast: &AST,
    file: &Path,
    inline_disables: &HashMap<usize, HashSet<String>>,
) -> Vec<LintFinding> {
    let mut findings = Vec::new();

    // ast.walk() finds TryCatch nodes in top-level statements and function bodies,
    // but does NOT recurse into try/catch bodies itself. We handle nested try-catch
    // by delegating recursion to check_stmts_for_empty_catch when a TryCatch is found.
    ast.walk(&mut |nodes: &[ASTNode]| {
        if let Some(ASTNode::Stmt(Stmt::TryCatch(data, pos))) = nodes.last() {
            if data.branch.statements().is_empty() {
                let (line, column) = line_and_column(*pos);
                let disabled =
                    empty_catch_disabled(line.unwrap_or(0), data.branch.end_position(), inline_disables);
                if !disabled {
                    findings.push(LintFinding {
                        rule: "rhai/empty-catch".to_string(),
                        level: LintLevel::Warn,
                        file: file.to_path_buf(),
                        line,
                        column,
                        message: "Empty catch block silently ignores errors".to_string(),
                    });
                }
            }
            // Manually recurse into try/catch bodies to catch nested try-catch
            check_stmts_for_empty_catch(data.body.statements(), file, inline_disables, &mut findings);
            check_stmts_for_empty_catch(data.branch.statements(), file, inline_disables, &mut findings);
        }
        true
    });

    findings
}

/// Vrai quand une directive `vynil-lint-disable rhai/empty-catch` se trouve sur une ligne du
/// bloc `try { } catch { }`, du `try` (où le constat est rapporté) à la fin du `catch`.
fn empty_catch_disabled(
    try_line: usize,
    catch_end: Position,
    inline_disables: &HashMap<usize, HashSet<String>>,
) -> bool {
    let last = catch_end.line().unwrap_or(try_line).max(try_line);
    (try_line..=last).any(|line| {
        inline_disables
            .get(&line)
            .is_some_and(|rules| rules.contains("rhai/empty-catch"))
    })
}

fn check_stmts_for_empty_catch(
    stmts: &[Stmt],
    file: &Path,
    inline_disables: &HashMap<usize, HashSet<String>>,
    findings: &mut Vec<LintFinding>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::TryCatch(data, pos) => {
                if data.branch.statements().is_empty() {
                    let (line, column) = line_and_column(*pos);
                    let disabled =
                        empty_catch_disabled(line.unwrap_or(0), data.branch.end_position(), inline_disables);
                    if !disabled {
                        findings.push(LintFinding {
                            rule: "rhai/empty-catch".to_string(),
                            level: LintLevel::Warn,
                            file: file.to_path_buf(),
                            line,
                            column,
                            message: "Empty catch block silently ignores errors".to_string(),
                        });
                    }
                }
                check_stmts_for_empty_catch(data.body.statements(), file, inline_disables, findings);
                check_stmts_for_empty_catch(data.branch.statements(), file, inline_disables, findings);
            }
            Stmt::Block(block) => {
                check_stmts_for_empty_catch(block.statements(), file, inline_disables, findings);
            }
            Stmt::If(flow_control, _) => {
                check_stmts_for_empty_catch(flow_control.body.statements(), file, inline_disables, findings);
                check_stmts_for_empty_catch(
                    flow_control.branch.statements(),
                    file,
                    inline_disables,
                    findings,
                );
            }
            Stmt::While(data, _) | Stmt::Do(data, ..) => {
                check_stmts_for_empty_catch(data.body.statements(), file, inline_disables, findings);
            }
            Stmt::For(data, _) => {
                check_stmts_for_empty_catch(data.2.body.statements(), file, inline_disables, findings);
            }
            _ => {}
        }
    }
}

const fn extract_position(e: &ParseError) -> (Option<usize>, Option<usize>) {
    (e.position().line(), e.position().position())
}

/// `(line, column)` 1-based d'une position Rhai ; une position absente donne `None`
/// aux deux, une colonne absente (début de ligne) ne donne que la ligne.
const fn line_and_column(pos: Position) -> LineColumn {
    (pos.line(), pos.position())
}

/// Position `(ligne, colonne)` 1-based du mot-clé `fn` d'une déclaration, d'après
/// le texte vérifié : l'AST Rhai ne positionne que le bloc de corps. En remontant
/// depuis la ligne de l'accolade ouvrante (sur celle-ci, seul le texte avant
/// l'accolade), la première ligne qui porte, hors commentaires (`//`, `/* */`
/// imbriqués) et littéraux (`"..."`, backtick, `'c'`), le mot `fn` suivi du nom
/// de la fonction puis de `(` — ligne et colonne (1-based, en caractères) de ce
/// `fn`. Introuvable, ou closure (`anon$…`) : la position du bloc de corps.
fn fn_keyword_position(source: &str, name: &str, body: Position) -> LineColumn {
    let body_position = line_and_column(body);
    if name.starts_with("anon$") {
        return body_position;
    }
    let Some(body_line) = body_position.0 else {
        return body_position;
    };
    let blanked = blank_comments_and_literals(source);
    let lines: Vec<&str> = blanked.lines().collect();
    let Some(brace_index) = body_line.checked_sub(1).filter(|index| *index < lines.len()) else {
        return body_position;
    };

    for (index, &line) in lines.iter().enumerate().take(body_line).rev() {
        // Sur la ligne de l'accolade ouvrante, seul le texte avant l'accolade
        // compte ; ailleurs, la ligne hors commentaires et littéraux — déjà
        // vidés d'espaces par `blank_comments_and_literals`.
        let text = if index == brace_index {
            body_position
                .1
                .and_then(|column| char_column_prefix(line, column))
                .unwrap_or("")
        } else {
            line
        };
        if let Some(column) = find_fn_keyword(text, name) {
            return (Some(index.saturating_add(1)), Some(column));
        }
    }

    body_position
}

/// Copie de `source` où le contenu des commentaires (`//` jusqu'à fin de ligne ;
/// `/* */` imbriqués, multi-lignes) et des littéraux (`"..."` avec échappements,
/// backtick multi-lignes, `'c'`) est remplacé par des espaces. Les retours à la
/// ligne sont préservés et chaque ligne garde le même nombre de caractères : les
/// colonnes 1-based en caractères de `source` restent valides sur la copie.
fn blank_comments_and_literals(source: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Code,
        LineComment,
        BlockComment { depth: usize },
        DoubleQuoted,
        Backtick,
        CharLiteral,
    }

    let mut masked = String::with_capacity(source.len());
    let mut mode = Mode::Code;
    // Vrai juste après un `\` dans un littéral : le caractère suivant est
    // échappé, jamais un délimiteur (les backticks n'ont pas d'échappement).
    let mut escaped = false;
    let mut chars = source.chars().peekable();
    while let Some(c) = chars.next() {
        match mode {
            Mode::Code => match c {
                '/' if chars.peek() == Some(&'/') => {
                    chars.next();
                    mode = Mode::LineComment;
                    masked.push(' ');
                    masked.push(' ');
                }
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    mode = Mode::BlockComment { depth: 1 };
                    masked.push(' ');
                    masked.push(' ');
                }
                '"' => {
                    mode = Mode::DoubleQuoted;
                    escaped = false;
                    masked.push(' ');
                }
                '`' => {
                    mode = Mode::Backtick;
                    escaped = false;
                    masked.push(' ');
                }
                '\'' => {
                    mode = Mode::CharLiteral;
                    escaped = false;
                    masked.push(' ');
                }
                _ => masked.push(c),
            },
            Mode::LineComment => {
                if c == '\n' || c == '\r' {
                    mode = Mode::Code;
                    masked.push(c);
                } else {
                    masked.push(' ');
                }
            }
            Mode::BlockComment { depth } => match c {
                '*' if chars.peek() == Some(&'/') => {
                    chars.next();
                    masked.push(' ');
                    masked.push(' ');
                    mode = if depth == 1 {
                        Mode::Code
                    } else {
                        Mode::BlockComment {
                            depth: depth.saturating_sub(1),
                        }
                    };
                }
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    masked.push(' ');
                    masked.push(' ');
                    mode = Mode::BlockComment {
                        depth: depth.saturating_add(1),
                    };
                }
                '\n' | '\r' => masked.push(c),
                _ => masked.push(' '),
            },
            Mode::DoubleQuoted | Mode::Backtick | Mode::CharLiteral => {
                if c == '\n' || c == '\r' {
                    masked.push(c);
                } else if escaped {
                    masked.push(' ');
                    escaped = false;
                } else if c == '\\' && mode != Mode::Backtick {
                    masked.push(' ');
                    escaped = true;
                } else if (c == '"' && mode == Mode::DoubleQuoted)
                    || (c == '`' && mode == Mode::Backtick)
                    || (c == '\'' && mode == Mode::CharLiteral)
                {
                    mode = Mode::Code;
                    masked.push(' ');
                } else {
                    masked.push(' ');
                }
            }
        }
    }
    masked
}

/// Colonne 1-based (en caractères) du mot-clé `fn` que `line` porte devant le nom
/// de fonction `name` puis `(` ; `None` si cette ligne ne le porte pas. Le mot `fn`
/// doit être isolé — pas collé à un autre identifiant.
fn find_fn_keyword(line: &str, name: &str) -> Option<usize> {
    for (byte_index, _) in line.char_indices() {
        if !line[byte_index..].starts_with("fn") {
            continue;
        }
        let before = &line[..byte_index];
        let glued_before = before
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        let after_keyword = line.get(byte_index.saturating_add(2)..).unwrap_or("");
        let glued_after = after_keyword
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        if glued_before || glued_after {
            continue;
        }
        let Some(after_name) = after_keyword.trim_start().strip_prefix(name) else {
            continue;
        };
        if after_name.trim_start().starts_with('(') {
            return Some(before.chars().count().saturating_add(1));
        }
    }
    None
}

/// Préfixe de `text` avant la colonne 1-based (en caractères) `column` ; `None`
/// si la colonne dépasse le texte.
fn char_column_prefix(text: &str, column: usize) -> Option<&str> {
    let (byte_index, _) = text.char_indices().nth(column.checked_sub(1)?)?;
    text.get(..byte_index)
}

fn check_unused_variables(
    ast: &AST,
    file: &Path,
    inline_disables: &HashMap<usize, HashSet<String>>,
) -> Vec<LintFinding> {
    let mut findings = Vec::new();
    let mut declarations: Vec<(String, Position)> = Vec::new();
    let mut used: HashMap<String, Position> = HashMap::new();

    // Collect variable declarations
    ast.walk(&mut |nodes: &[ASTNode]| {
        if let Some(ASTNode::Stmt(Stmt::Var(var_data, _, pos))) = nodes.last() {
            let (ident, _, _) = &**var_data;
            declarations.push((ident.name.to_string(), *pos));
        }
        true
    });

    // Collect variable usages — use explicit traversal instead of ast.walk() because
    // walk() does not descend into try-catch blocks, causing false positives for
    // variables used only inside try { } bodies.
    collect_used_vars_stmts(ast.statements(), &mut used);
    for fn_def in ast.iter_fn_def() {
        collect_used_vars_stmts(fn_def.body.statements(), &mut used);
    }

    // Check for shadowing (scope-aware: sibling try/if/for blocks don't count)
    {
        let mut scope: Vec<HashSet<String>> = vec![HashSet::new()];
        check_shadowing_scoped(ast.statements(), file, &mut scope, &mut findings);
        for fn_def in ast.iter_fn_def() {
            let params: HashSet<String> = fn_def
                .params
                .iter()
                .map(std::string::ToString::to_string)
                .collect();
            let mut fn_scope: Vec<HashSet<String>> = vec![params];
            check_shadowing_scoped(fn_def.body.statements(), file, &mut fn_scope, &mut findings);
        }
    }

    // Check for unused variables
    for (name, pos) in declarations {
        if !name.starts_with('_') && !used.contains_key(&name) {
            let (line, column) = line_and_column(pos);
            let disabled = line.is_some_and(|l| {
                inline_disables
                    .get(&l)
                    .is_some_and(|rules| rules.contains("rhai/unused-variable"))
            });
            if !disabled {
                findings.push(LintFinding {
                    rule: "rhai/unused-variable".to_string(),
                    level: LintLevel::Warn,
                    file: file.to_path_buf(),
                    line,
                    column,
                    message: format!("Variable `{name}` is declared but never used"),
                });
            }
        }
    }

    findings
}

fn check_unused_parameters(
    ast: &AST,
    file: &Path,
    source: &str,
    config: &LintConfig,
    inline_disables: &HashMap<usize, HashSet<String>>,
) -> Vec<LintFinding> {
    // Aggregate all inline-disabled rules across the file for file-level suppression
    let file_disabled: HashSet<String> = inline_disables
        .values()
        .flat_map(|rules| rules.iter().cloned())
        .collect();

    let mut findings = Vec::new();

    for fn_def in ast.iter_fn_def() {
        let mut used_params: HashMap<String, Position> = HashMap::new();
        collect_used_vars_stmts(fn_def.body.statements(), &mut used_params);

        let (fn_line, fn_column) = fn_keyword_position(source, &fn_def.name, fn_def.body.position());
        for param_name in &fn_def.params {
            let param_str = param_name.to_string();
            if !param_str.starts_with('_')
                && !used_params.contains_key(&param_str)
                && let Some(level) =
                    config.resolve_level("rhai/unused-parameter", file, LintLevel::Warn, &file_disabled)
            {
                findings.push(LintFinding {
                    rule: "rhai/unused-parameter".to_string(),
                    level,
                    file: file.to_path_buf(),
                    line: fn_line,
                    column: fn_column,
                    message: format!(
                        "Parameter `{}` in function `{}` is never used",
                        param_str, fn_def.name
                    ),
                });
            }
        }
    }

    findings
}

fn is_core_script(file: &Path) -> bool {
    if let Some(file_name) = file.file_name().and_then(|n| n.to_str())
        && (file_name == "build.rhai" || file_name == "validate.rhai")
    {
        return true;
    }
    file.to_string_lossy().contains("handlebars/helpers/")
}

fn check_wrong_api_mode(file: &Path, ast: &AST) -> Vec<LintFinding> {
    let mut findings = Vec::new();

    if !is_core_script(file) {
        return findings;
    }

    ast.walk(&mut |nodes: &[ASTNode]| {
        if let Some(ASTNode::Expr(Expr::FnCall(fn_call, pos))) = nodes.last() {
            let fn_name = if is_k8s_module_resource(fn_call) {
                "k8s::resource".to_string()
            } else {
                fn_call.name.to_string()
            };
            if fn_name == "k8s::resource" || FULL_ONLY_FUNCTIONS.contains(&fn_name.as_str()) {
                let (line, column) = line_and_column(*pos);
                findings.push(LintFinding {
                    rule: "rhai/wrong-api-mode".to_string(),
                    level: LintLevel::Warn,
                    file: file.to_path_buf(),
                    line,
                    column,
                    message: format!("Function `{fn_name}` is not available in core mode scripts"),
                });
            }
        }
        true
    });

    findings
}

/// Extract the leftmost property name from a Rhai dot-chain RHS.
///
/// Rhai compiles `a.b.c` right-associatively as `Dot(Variable(a), Dot(Property(b), Property(c)))`,
/// so the first property accessed on `a` is the `lhs` of the nested `Dot`, not a direct child.
fn first_property_in_dot_chain(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Property(prop_data, _) => Some(&prop_data.2),
        Expr::Dot(inner_data, _, _) => first_property_in_dot_chain(&inner_data.lhs),
        _ => None,
    }
}

fn check_wrong_package_type(ast: &AST, file: &Path, pkg: &VynilPackageSource) -> Vec<LintFinding> {
    let mut findings = Vec::new();

    if pkg.metadata.usage != VynilPackageType::System {
        return findings;
    }

    // Context builder hooks in files/ are explicitly allowed to work with tenant data
    if file.starts_with("files/") {
        return findings;
    }

    ast.walk(&mut |nodes: &[ASTNode]| {
        if let Some(ASTNode::Expr(expr)) = nodes.last() {
            match expr {
                Expr::Variable(var_data, _, pos) => {
                    let (_, name, _, _) = &**var_data;
                    if *name == "tenant" {
                        let (line, column) = line_and_column(*pos);
                        findings.push(LintFinding {
                            rule: "rhai/wrong-package-type".to_string(),
                            level: LintLevel::Warn,
                            file: file.to_path_buf(),
                            line,
                            column,
                            message: "System packages cannot access tenant context".to_string(),
                        });
                    }
                }
                Expr::Dot(data, _, _) => {
                    if let Expr::Variable(var_data, _, _) = &data.lhs {
                        let (_, var_name, _, _) = &**var_data;
                        if *var_name == "context" {
                            // In Rhai's AST, `context.namespace.ha` is right-associative:
                            // Dot(Variable("context"), Dot(Property("namespace"), Property("ha")))
                            // So the first property is the leftmost node of the rhs chain.
                            if let Some(prop) = first_property_in_dot_chain(&data.rhs)
                                && (prop == "namespace" || prop == "tenant")
                            {
                                let (line, column) = line_and_column(data.rhs.position());
                                findings.push(LintFinding {
                                    rule: "rhai/wrong-package-type".to_string(),
                                    level: LintLevel::Warn,
                                    file: file.to_path_buf(),
                                    line,
                                    column,
                                    message: format!(
                                        "System packages cannot access context.{prop} (not available for type:system)",
                                    ),
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        true
    });

    findings
}

fn check_context_hook_no_return(ast: &AST, file: &Path) -> Vec<LintFinding> {
    let mut findings = Vec::new();

    if !file.to_string_lossy().contains("context_") {
        return findings;
    }

    let mut has_valid_return = false;

    for fn_def in ast.iter_fn_def() {
        let stmts = fn_def.body.iter().collect::<Vec<_>>();
        if let Some(Stmt::Return(..) | Stmt::Expr(..)) = stmts.last() {
            has_valid_return = true;
            break;
        }
    }

    if !has_valid_return {
        let stmts = ast.statements();
        if let Some(Stmt::Return(..) | Stmt::Expr(..)) = stmts.last() {
            has_valid_return = true;
        }
    }

    if !has_valid_return {
        findings.push(LintFinding {
            rule: "rhai/context-hook-no-return".to_string(),
            level: LintLevel::Error,
            file: file.to_path_buf(),
            line: None,
            column: None,
            message: "Context hook must return the context".to_string(),
        });
    }

    findings
}

/// Bare helper names that have a module spelling, with the qualified spelling to use instead.
const MODULE_FUNCTIONS: &[(&str, &str)] = &[
    ("base64_encode", "core::base64_encode"),
    ("base64_decode", "core::base64_decode"),
    ("url_encode", "core::url_encode"),
    ("json_encode", "core::json_encode"),
    ("json_encode_escape", "core::json_encode_escape"),
    ("json_decode", "core::json_decode"),
    ("to_decimal", "core::to_decimal"),
    ("basename", "core::basename"),
    ("dirname", "core::dirname"),
    ("regex_is_match", "core::regex_is_match"),
    ("sleep", "core::sleep"),
    ("date_now", "core::date_now"),
    ("glob", "core::glob"),
    ("yaml_encode", "core::yaml_encode"),
    ("yaml_decode", "core::yaml_decode"),
    ("yaml_decode_multi", "core::yaml_decode_multi"),
    ("get_env", "host::get_env"),
    ("log_debug", "host::log_debug"),
    ("log_info", "host::log_info"),
    ("log_warn", "host::log_warn"),
    ("log_error", "host::log_error"),
    ("file_read", "host::file_read"),
    ("file_write", "host::file_write"),
    ("file_copy", "host::file_copy"),
    ("create_dir", "host::create_dir"),
    ("read_dir", "host::read_dir"),
    ("is_file", "host::is_file"),
    ("is_dir", "host::is_dir"),
    ("shell_run", "host::shell_run"),
    ("shell_output", "host::shell_output"),
    ("sha256", "crypto::sha256"),
    ("crc32_hash", "crypto::crc32_hash"),
    ("bcrypt_hash", "crypto::bcrypt_hash"),
    ("new_argon", "crypto::new_argon"),
    ("gen_private_key", "crypto::gen_private_key"),
    ("semver_from", "semver::from"),
    ("gen_password", "password::gen"),
    ("gen_password_alphanum", "password::gen_alphanum"),
    ("new_http_client", "http::new_client"),
    ("new_client", "http::new_client"),
    ("http_get_yaml", "http::get_yaml"),
    ("headers_get", "http::headers_get"),
    ("headers_has", "http::headers_has"),
    ("json_subset", "http::json_subset"),
    ("json_equal", "http::json_equal"),
    ("k8s_resource", "k8s::resource"),
    ("new_k8s_raw", "k8s::new_raw"),
    ("update_k8s_crd_cache", "k8s::update_crd_cache"),
    ("get_deployment", "k8s::get_deployment"),
    ("get_deamonset", "k8s::get_deamonset"),
    ("get_statefulset", "k8s::get_statefulset"),
    ("get_job", "k8s::get_job"),
    ("new_registry", "oci::new_registry"),
    ("get_auth_from_file", "oci::get_auth_from_file"),
    ("s3_get_yaml", "s3::get_yaml"),
    ("s3_list_keys", "s3::list_keys"),
];

fn check_prefer_module(
    ast: &AST,
    file: &Path,
    config: &LintConfig,
    inline_disables: &HashMap<usize, HashSet<String>>,
) -> Vec<LintFinding> {
    let mut findings = Vec::new();
    let local_functions: HashSet<&str> = ast.iter_fn_def().map(|f| f.name.as_str()).collect();

    ast.walk(&mut |nodes: &[ASTNode]| {
        if let Some(ASTNode::Expr(Expr::FnCall(fn_call, pos))) = nodes.last()
            && fn_call.namespace.is_empty()
            && !local_functions.contains(fn_call.name.as_str())
            && let Some((bare, qualified)) = MODULE_FUNCTIONS
                .iter()
                .find(|(bare, _)| *bare == fn_call.name.as_str())
        {
            let (line, column) = line_and_column(*pos);
            let disabled = line
                .and_then(|l| inline_disables.get(&l))
                .cloned()
                .unwrap_or_default();
            if let Some(level) = config.resolve_level("rhai/prefer-module", file, LintLevel::Warn, &disabled)
            {
                findings.push(LintFinding {
                    rule: "rhai/prefer-module".to_string(),
                    level,
                    file: file.to_path_buf(),
                    line,
                    column,
                    message: format!("`{bare}(...)` is called by its global name; use `{qualified}(...)`"),
                });
            }
        }
        true
    });

    findings
}

/// `true` for `k8s::resource(...)`, the module spelling of `k8s_resource(...)`.
fn is_k8s_module_resource(call: &FnCallExpr) -> bool {
    call.name.as_str() == "resource" && call.namespace.path.len() == 1 && call.namespace.root() == "k8s"
}

fn check_k8s_resource_plural(
    ast: &AST,
    file: &Path,
    config: &LintConfig,
    inline_disables: &HashMap<usize, HashSet<String>>,
) -> Vec<LintFinding> {
    let mut findings = Vec::new();

    ast.walk(&mut |nodes: &[ASTNode]| {
        if let Some(ASTNode::Expr(Expr::FnCall(fn_call, _))) = nodes.last()
            && (fn_call.name.as_str() == "k8s_resource" || is_k8s_module_resource(fn_call))
            && let Some(Expr::StringConstant(kind, pos)) = fn_call.args.first()
            && let Some((_, singular)) = K8S_RESOURCE_PLURAL_KINDS
                .iter()
                .find(|(plural, _)| *plural == kind.as_str())
        {
            let (line, column) = line_and_column(*pos);
            let disabled = line
                .and_then(|l| inline_disables.get(&l))
                .cloned()
                .unwrap_or_default();
            if let Some(level) =
                config.resolve_level("rhai/k8s-resource-plural", file, LintLevel::Warn, &disabled)
            {
                let spelling = if is_k8s_module_resource(fn_call) {
                    "k8s::resource"
                } else {
                    "k8s_resource"
                };
                findings.push(LintFinding {
                    rule: "rhai/k8s-resource-plural".to_string(),
                    level,
                    file: file.to_path_buf(),
                    line,
                    column,
                    message: format!(
                        "`{spelling}(\"{kind}\", ...)` uses plural kind; use \"{singular}\" instead"
                    ),
                });
            }
        }
        true
    });

    findings
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::vynilpackage::read_package_yaml;

    fn get_fixture_dir(name: &str) -> PathBuf {
        let base = env!("CARGO_MANIFEST_DIR");
        PathBuf::from(format!("{base}/tests/fixtures/lint/{name}/"))
    }

    #[test]
    fn rhai_syntax_error_detected() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let x = ;";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/syntax"),
            "Expected rhai/syntax finding"
        );
    }

    #[test]
    fn valid_rhai_no_syntax_error() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let x = 1;";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/syntax"),
            "Expected no rhai/syntax finding"
        );
    }

    #[test]
    fn resolved_import_no_error() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = r#"import "mylib" as lib;"#;
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/unresolved-import"),
            "Expected no rhai/unresolved-import finding"
        );
    }

    #[test]
    fn unresolved_import_produces_error() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = r#"import "nonexistent" as x;"#;
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/unresolved-import"),
            "Expected rhai/unresolved-import finding"
        );
    }

    #[test]
    fn unresolved_import_no_duplicate() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = r#"import "nonexistent" as x;"#;
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        let count = findings
            .iter()
            .filter(|f| f.rule == "rhai/unresolved-import")
            .count();
        assert_eq!(count, 1, "Expected exactly 1 unresolved-import, got {count}");
    }

    // ── #361-T5 : imports des exports inter-packages ─────────────────────────

    /// Scenario: import of a declared service key is accepted
    ///
    /// Un paquet déclarant `tenant_service: auth` et un script avec
    /// `import "auth" as a;` : aucun diagnostic d'import introuvable (la clé
    /// déclarée vaut import résolu, avec ou sans `imports_dir/<clé>.rhai`),
    /// et un import d'une clé non déclarée reste signalé.
    #[test]
    fn import_of_a_declared_service_key_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let yaml_path = dir.path().join("package.yaml");
        std::fs::write(
            &yaml_path,
            "\
apiVersion: v1
kind: VynilPackage
metadata:
  name: test-imports
  category: test
  description: Test package for exports imports
  type: tenant
  features: []
requirements:
  - tenant_service: auth
",
        )
        .unwrap();
        let pkg = read_package_yaml(&yaml_path).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(dir.path(), dir.path(), None, &pkg, &config);

        let findings = checker.check_file(&PathBuf::from("test.rhai"), r#"import "auth" as a;"#);
        assert!(
            !findings.iter().any(|f| f.rule == "rhai/unresolved-import"),
            "Expected no rhai/unresolved-import finding for the declared key"
        );

        let findings = checker.check_file(&PathBuf::from("other.rhai"), r#"import "notdeclared" as x;"#);
        assert!(
            findings
                .iter()
                .any(|f| f.rule == "rhai/unresolved-import" && f.message.contains("notdeclared")),
            "an import of a key that is not declared must stay flagged"
        );
    }

    /// Scenario: import of a declared service key is accepted — clé déclarée en
    /// `recommandations` seulement (jamais en `requirements`) : `import "auth"`
    /// n'est pas signalé. Tombe si `is_declared_export_key` ignore
    /// `recommandations`.
    #[test]
    fn import_of_a_recommanded_service_key_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let yaml_path = dir.path().join("package.yaml");
        std::fs::write(
            &yaml_path,
            "\
apiVersion: v1
kind: VynilPackage
metadata:
  name: test-imports
  category: test
  description: Test package for exports imports
  type: tenant
  features: []
requirements: []
recommandations:
  - tenant_service: auth
",
        )
        .unwrap();
        let pkg = read_package_yaml(&yaml_path).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(dir.path(), dir.path(), None, &pkg, &config);

        let findings = checker.check_file(&PathBuf::from("test.rhai"), r#"import "auth" as a;"#);
        assert!(
            !findings.iter().any(|f| f.rule == "rhai/unresolved-import"),
            "Expected no rhai/unresolved-import finding for the recommanded key"
        );
    }

    /// Scenario: import of a declared service key is accepted — moitié « avec
    /// `exports::imports_dir()/<clé>.rhai` » : la clé déclarée vaut import
    /// résolu même quand le fichier du répertoire d'imports existe (relance en
    /// sous-processus avec `VYNIL_IMPORTS_DIR` sur un répertoire contenant
    /// `auth.rhai`, process-global, `set_var` unsafe en edition 2024).
    #[test]
    fn import_of_a_declared_service_key_is_accepted_with_the_import_file_present() {
        if std::env::var_os("VYNIL_LINT_SUBPROCESS").is_none() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("auth.rhai"), "fn ping() { 1 }").unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "linting::rhai_checker::tests::import_of_a_declared_service_key_is_accepted_with_the_import_file_present",
                ])
                .env("VYNIL_IMPORTS_DIR", dir.path())
                .env("VYNIL_LINT_SUBPROCESS", "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "le test en sous-processus (VYNIL_IMPORTS_DIR temporaire) doit réussir : {stdout}"
            );
            assert!(
                stdout.contains("1 passed"),
                "le sous-processus doit exécuter exactement ce test, pas 0 test : {stdout}"
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let yaml_path = dir.path().join("package.yaml");
        std::fs::write(
            &yaml_path,
            "\
apiVersion: v1
kind: VynilPackage
metadata:
  name: test-imports
  category: test
  description: Test package for exports imports
  type: tenant
  features: []
requirements:
  - tenant_service: auth
",
        )
        .unwrap();
        let pkg = read_package_yaml(&yaml_path).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(dir.path(), dir.path(), None, &pkg, &config);

        let findings = checker.check_file(&PathBuf::from("test.rhai"), r#"import "auth" as a;"#);
        assert!(
            !findings.iter().any(|f| f.rule == "rhai/unresolved-import"),
            "la clé déclarée doit valoir import résolu même avec imports_dir/<clé>.rhai présent"
        );
    }

    #[test]
    #[ignore = "dead code detection in function bodies requires private AST API access"]
    fn dead_code_after_return_detected() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "fn foo() { return 1; let x = 2; }";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/dead-code"),
            "Expected rhai/dead-code finding"
        );
    }

    #[test]
    fn unused_script_produces_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let install_source = "fn run() {}";
        let _ = checker.check_file(&PathBuf::from("scripts/install.rhai"), install_source);

        let findings = checker.finalize();

        assert!(
            findings
                .iter()
                .any(|f| f.rule == "rhai/unused-script" && f.message.contains("orphan")),
            "Expected rhai/unused-script finding for orphan"
        );
    }

    /// Scenario : unused-script reports a package-relative path.
    #[test]
    fn unused_script_reports_a_package_relative_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("scripts")).expect("create scripts dir");
        std::fs::write(
            dir.path().join("scripts/orphan.rhai"),
            "fn unused_helper() { 42 }\n",
        )
        .expect("write orphan.rhai");

        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let checker = RhaiChecker::new(dir.path(), &base_dir, None, &pkg, &config);

        let findings = checker.finalize();

        let orphan = findings
            .iter()
            .find(|f| f.rule == "rhai/unused-script")
            .expect("expected a rhai/unused-script finding for the orphan script");
        assert_eq!(
            orphan.file,
            PathBuf::from("scripts/orphan.rhai"),
            "le finding unused-script doit porter le chemin relatif au paquet (scripts/orphan.rhai)"
        );
    }

    #[test]
    fn lifecycle_hook_script_not_flagged_as_unused() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        // Simulate a lifecycle hook script (has a run function, never imported)
        let hook_source = "fn run(instance, context) { context }";
        let _ = checker.check_file(&PathBuf::from("scripts/install_post.rhai"), hook_source);

        let findings = checker.finalize();

        assert!(
            !findings
                .iter()
                .any(|f| f.rule == "rhai/unused-script" && f.message.contains("install_post")),
            "Lifecycle hook with run() should not be flagged as unused"
        );
    }

    #[test]
    fn used_variable_no_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let x = 1; x + 1;";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/unused-variable"),
            "Expected no rhai/unused-variable finding"
        );
    }

    #[test]
    fn unused_variable_produces_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let unused = 42;";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            findings
                .iter()
                .any(|f| f.rule == "rhai/unused-variable" && f.message.contains("unused")),
            "Expected rhai/unused-variable finding for 'unused'"
        );
    }

    #[test]
    fn variable_used_in_assignment_rhs_no_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        // `ing` used as RHS of a property assignment — must not be flagged
        let source = r#"
            let obj = #{};
            let ing = #{spec: #{rules: [#{host: "h"}]}};
            obj.host = ing.spec.rules[0].host;
        "#;
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings
                .iter()
                .any(|f| f.rule == "rhai/unused-variable" && f.message.contains("`ing`")),
            "Variable used in assignment RHS should not be flagged as unused"
        );
    }

    #[test]
    fn variable_used_in_assignment_lhs_no_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        // `obj` used as LHS target of an assignment — must not be flagged
        let source = "let obj = #{}; obj.x = 1;";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings
                .iter()
                .any(|f| f.rule == "rhai/unused-variable" && f.message.contains("`obj`")),
            "Variable used as assignment LHS should not be flagged as unused"
        );
    }

    #[test]
    fn underscore_variable_ignored() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let _unused = 42;";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/unused-variable"),
            "Expected no rhai/unused-variable finding for underscore-prefixed variables"
        );
    }

    #[test]
    fn shadowed_variable_produces_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let x = 1; let x = 2;";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/shadowed-variable"),
            "Expected rhai/shadowed-variable finding"
        );
    }

    #[test]
    fn shadowed_variable_no_duplicate() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let x = 1; let x = 2;";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        let count = findings
            .iter()
            .filter(|f| f.rule == "rhai/shadowed-variable")
            .count();
        assert_eq!(
            count, 1,
            "Expected exactly 1 shadowed-variable warning, got {count}"
        );
    }

    #[test]
    fn unused_parameter_produces_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "fn foo(used, unused) { used }";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            findings
                .iter()
                .any(|f| f.rule == "rhai/unused-parameter" && f.message.contains("unused")),
            "Expected rhai/unused-parameter finding for 'unused'"
        );
    }

    #[test]
    fn unused_function_produces_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "fn helper() { 42 }";
        let _ = checker.check_file(&PathBuf::from("test.rhai"), source);

        let findings = checker.finalize();

        assert!(
            findings
                .iter()
                .any(|f| f.rule == "rhai/unused-function" && f.message.contains("helper")),
            "Expected rhai/unused-function finding for 'helper'"
        );
    }

    #[test]
    fn run_function_not_flagged_as_unused() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "fn run(inst, ctx, args) { 42 }";
        let _ = checker.check_file(&PathBuf::from("test.rhai"), source);

        let findings = checker.finalize();

        assert!(
            !findings
                .iter()
                .any(|f| f.rule == "rhai/unused-function" && f.message.contains("run")),
            "Expected no rhai/unused-function finding for 'run' entry point"
        );
    }

    #[test]
    fn full_api_in_core_script_warns() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = r#"let r = k8s_resource("Pod");"#;
        let findings = checker.check_file(&PathBuf::from("handlebars/helpers/test.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/wrong-api-mode"),
            "Expected rhai/wrong-api-mode finding for k8s_resource in core script"
        );
    }

    #[test]
    fn full_api_in_lifecycle_script_ok() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = r#"let r = k8s_resource("Pod");"#;
        let findings = checker.check_file(&PathBuf::from("scripts/install.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/wrong-api-mode"),
            "Expected no rhai/wrong-api-mode finding for k8s_resource in lifecycle script"
        );
    }

    #[test]
    fn context_hook_with_return_ok() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "fn run(inst, ctx, args) { ctx.extra = 1; return ctx; }";
        let findings = checker.check_file(&PathBuf::from("scripts/context_post.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/context-hook-no-return"),
            "Expected no rhai/context-hook-no-return finding for valid context hook"
        );
    }

    #[test]
    fn context_hook_without_return_errors() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let x = 1;";
        let findings = checker.check_file(&PathBuf::from("scripts/context_post.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/context-hook-no-return"),
            "Expected rhai/context-hook-no-return finding for context hook without return"
        );
    }

    #[test]
    fn tenant_access_in_system_package_warns() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let name = tenant.name;";
        let findings = checker.check_file(&PathBuf::from("scripts/tenant_in_system.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/wrong-package-type"),
            "Expected rhai/wrong-package-type finding for tenant access"
        );
    }

    #[test]
    fn parameter_used_in_method_call_arg_no_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        // context is used only as a method call argument — rhai 1.20+ ast.walk() missed these
        let source = r"fn run(instance, context) {
  instance.set_services([#{ key: context.ns }]);
}";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings
                .iter()
                .any(|f| f.rule == "rhai/unused-parameter" && f.message.contains("context")),
            "context used as method call arg should not be flagged as unused"
        );
    }

    #[test]
    fn underscore_parameter_no_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "fn run(instance, _context) { instance.foo(); }";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/unused-parameter"),
            "_context should not be flagged as unused parameter"
        );
    }

    #[test]
    fn sibling_try_blocks_no_shadowing_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        // Two `let api` in sibling try blocks — not true shadowing
        let source = r"fn run(ctx) {
  try { let api = ctx.a; api.get(); } catch {}
  try { let api = ctx.b; api.get(); } catch {}
}";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/shadowed-variable"),
            "Same variable name in sibling try blocks should not be flagged as shadowing"
        );
    }

    #[test]
    fn nested_block_shadowing_still_warns() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        // let x declared in outer scope then re-declared in inner block — real shadowing
        let source = "fn run() { let x = 1; if true { let x = 2; x } }";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/shadowed-variable"),
            "Variable re-declared in nested scope should still be flagged"
        );
    }

    #[test]
    fn parameter_used_in_if_expr_no_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        // context is used inside an if-expression used as init value (Expr::Stmt case)
        let source = r"fn template(_instance, context) {
    let replicas = if context.cluster.ha { 2 } else { 1 };
    replicas
}";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings
                .iter()
                .any(|f| f.rule == "rhai/unused-parameter" && f.message.contains("context")),
            "context used in if-expression init should not be flagged as unused"
        );
    }

    #[test]
    fn parameter_used_in_closure_operator_no_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        // v and app_version are used inside a closure body that is a Stmt::FnCall (operator)
        let source = r#"fn run(args) {
    let app_version = "1.0.0";
    let more = [1,2,3].filter(|v| v >= 2); // vynil-lint-disable rhai/unused-parameter
    more
}"#;
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings
                .iter()
                .any(|f| f.rule == "rhai/unused-parameter" && f.message.contains("\"v\"")),
            "v used in closure operator body should not be flagged as unused"
        );
    }

    #[test]
    fn inline_disable_suppresses_unused_parameter() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "fn foo(used, unused) { used } // vynil-lint-disable rhai/unused-parameter";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/unused-parameter"),
            "inline disable should suppress rhai/unused-parameter"
        );
    }

    #[test]
    fn inline_disable_suppresses_unused_variable() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let x = 1; // vynil-lint-disable rhai/unused-variable\nlet used = 2;\nused";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/unused-variable"),
            "inline disable should suppress rhai/unused-variable"
        );
    }

    #[test]
    fn variable_used_in_try_block_no_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let x = 1;\ntry { let _r = x + 1; } catch {}";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings
                .iter()
                .any(|f| f.rule == "rhai/unused-variable" && f.message.contains("`x`")),
            "variable used inside try block should not be flagged as unused"
        );
    }

    #[test]
    fn variable_used_via_dot_access_no_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "fn run(ctx) {\n  let obj = ctx.values;\n  obj.name\n}";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings
                .iter()
                .any(|f| f.rule == "rhai/unused-variable" && f.message.contains("`obj`")),
            "variable used as dot-access base should not be flagged as unused"
        );
    }

    #[test]
    fn empty_catch_warns() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "try { let _x = 1; } catch {}";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/empty-catch"),
            "empty catch block should be flagged as rhai/empty-catch"
        );
    }

    #[test]
    fn non_empty_catch_no_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = r"try { let _x = 1; } catch(e) { print(e); }";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/empty-catch"),
            "non-empty catch block should not be flagged"
        );
    }

    #[test]
    fn undefined_variable_in_function_produces_error() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "fn run(instance, context) { log_info(con_bug_text.toto); }";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            findings
                .iter()
                .any(|f| f.rule == "rhai/undefined-variable" && f.message.contains("con_bug_text")),
            "Expected rhai/undefined-variable for 'con_bug_text'"
        );
    }

    #[test]
    fn function_params_not_flagged_as_undefined() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "fn run(instance, context) { log_info(context.field); }";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/undefined-variable"),
            "Function parameters should not be flagged as undefined"
        );
    }

    #[test]
    fn let_variable_not_flagged_as_undefined() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "fn run(instance, context) { let x = context.field; log_info(x.foo); }";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/undefined-variable"),
            "Let-declared variables should not be flagged as undefined"
        );
    }

    #[test]
    fn catch_variable_not_flagged_as_undefined() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = r"fn run(instance, context) { try { log_info(context.x); } catch(e) { log_warn(e); } }";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings
                .iter()
                .any(|f| f.rule == "rhai/undefined-variable" && f.message.contains("`e`")),
            "Catch-bound variable should not be flagged as undefined"
        );
    }

    #[test]
    fn inline_disable_suppresses_undefined_variable() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "fn run(instance, context) { log_info(con_bug_text.toto); } // vynil-lint-disable rhai/undefined-variable";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/undefined-variable"),
            "inline disable should suppress rhai/undefined-variable"
        );
    }

    #[test]
    fn inline_disable_suppresses_empty_catch() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "try { let _x = 1; } catch {} // vynil-lint-disable rhai/empty-catch";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/empty-catch"),
            "inline disable should suppress rhai/empty-catch"
        );
    }

    #[test]
    fn inline_disable_on_the_catch_line_suppresses_empty_catch() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let x = 0;\ntry {\n    x = 1;\n} catch {} // vynil-lint-disable rhai/empty-catch\n";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/empty-catch"),
            "la directive sur la ligne du catch doit supprimer rhai/empty-catch : {findings:?}"
        );
    }

    #[test]
    fn inline_disable_inside_the_try_block_suppresses_empty_catch() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "let x = 0;\ntry {\n    x = 1; // vynil-lint-disable rhai/empty-catch\n} catch {}\n";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/empty-catch"),
            "la directive entre le try et le catch doit supprimer rhai/empty-catch : {findings:?}"
        );
    }

    #[test]
    fn inline_disable_after_the_catch_does_not_suppress_empty_catch() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source =
            "let x = 0;\ntry {\n    x = 1;\n} catch {}\nx = 2; // vynil-lint-disable rhai/empty-catch\n";
        let findings = checker.check_file(&PathBuf::from("test.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/empty-catch"),
            "une directive après le bloc ne doit rien supprimer"
        );
    }

    #[test]
    fn k8s_resource_plural_kind_produces_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = r#"let s = k8s_resource("Secrets", "ns").get("my-secret");"#;
        let findings = checker.check_file(&PathBuf::from("install.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/k8s-resource-plural"),
            "Expected rhai/k8s-resource-plural warning for plural kind"
        );
    }

    fn findings_of(file: &str, source: &str) -> Vec<LintFinding> {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);
        checker.check_file(&PathBuf::from(file), source)
    }

    fn prefer_module_findings(source: &str) -> Vec<LintFinding> {
        findings_of("install.rhai", source)
            .into_iter()
            .filter(|f| f.rule == "rhai/prefer-module")
            .collect()
    }

    #[test]
    fn bare_module_function_produces_prefer_module_warning() {
        let findings = prefer_module_findings("fn run(instance, context) {\n    log_info(\"hello\");\n}");
        assert_eq!(findings.len(), 1, "one bare call, one finding: {findings:?}");
        assert_eq!(findings[0].level, LintLevel::Warn);
        assert_eq!(findings[0].line, Some(2));
        assert!(
            findings[0].message.contains("`log_info(...)`")
                && findings[0].message.contains("`host::log_info(...)`"),
            "message must name both spellings: {}",
            findings[0].message
        );
    }

    #[test]
    fn qualified_module_call_no_prefer_module_warning() {
        let findings = prefer_module_findings(
            "fn run(instance, context) { host::log_info(core::json_encode(context)); \"a\".to_upper(); }",
        );
        assert!(findings.is_empty(), "qualified calls are fine: {findings:?}");
    }

    #[test]
    fn bare_semver_from_names_semver_from() {
        let findings =
            prefer_module_findings("let v = semver_from(\"1.0.0\"); let p = gen_password_alphanum(8);");
        let messages: Vec<&str> = findings.iter().map(|f| f.message.as_str()).collect();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(messages[0].contains("`semver::from(...)`"), "{}", messages[0]);
        assert!(
            messages[1].contains("`password::gen_alphanum(...)`"),
            "{}",
            messages[1]
        );
    }

    #[test]
    fn locally_defined_function_not_flagged_as_bare_module_function() {
        let findings =
            prefer_module_findings("fn log_info(m) { m }\nfn run(instance, context) { log_info(\"x\"); }");
        assert!(
            findings.is_empty(),
            "a local function is not the host one: {findings:?}"
        );
    }

    #[test]
    fn bare_client_names_name_their_module_spelling() {
        let pairs = [
            ("new_http_client", "http::new_client"),
            ("new_client", "http::new_client"),
            ("http_get_yaml", "http::get_yaml"),
            ("headers_get", "http::headers_get"),
            ("headers_has", "http::headers_has"),
            ("json_subset", "http::json_subset"),
            ("json_equal", "http::json_equal"),
            ("k8s_resource", "k8s::resource"),
            ("new_k8s_raw", "k8s::new_raw"),
            ("update_k8s_crd_cache", "k8s::update_crd_cache"),
            ("get_deployment", "k8s::get_deployment"),
            ("get_deamonset", "k8s::get_deamonset"),
            ("get_statefulset", "k8s::get_statefulset"),
            ("get_job", "k8s::get_job"),
            ("new_registry", "oci::new_registry"),
            ("get_auth_from_file", "oci::get_auth_from_file"),
            ("s3_get_yaml", "s3::get_yaml"),
            ("s3_list_keys", "s3::list_keys"),
        ];
        for (bare, qualified) in pairs {
            let findings = prefer_module_findings(&format!("{bare}(x);"));
            assert_eq!(findings.len(), 1, "{bare}: {findings:?}");
            assert!(
                findings[0].message.contains(&format!("`{qualified}(...)`")),
                "{}",
                findings[0].message
            );
        }
    }

    #[test]
    fn qualified_k8s_resource_plural_kind_produces_warning() {
        let findings = findings_of("install.rhai", r#"let s = k8s::resource("Secrets", "ns");"#);
        let plural: Vec<&LintFinding> = findings
            .iter()
            .filter(|f| f.rule == "rhai/k8s-resource-plural")
            .collect();
        assert_eq!(plural.len(), 1, "{findings:?}");
        assert!(
            plural[0].message.starts_with("`k8s::resource(\"Secrets\", ...)`"),
            "the message shows the spelling of the call: {}",
            plural[0].message
        );
    }

    #[test]
    fn resource_of_another_namespace_is_not_a_k8s_resource() {
        let findings = findings_of(
            "handlebars/helpers/test.rhai",
            r#"let a = other::resource("Secrets"); let b = resource("Secrets");"#,
        );
        assert!(
            !findings
                .iter()
                .any(|f| f.rule == "rhai/k8s-resource-plural" || f.rule == "rhai/wrong-api-mode"),
            "{findings:?}"
        );
    }

    #[test]
    fn qualified_full_api_in_core_script_warns() {
        let findings = findings_of("handlebars/helpers/test.rhai", r#"let r = k8s::resource("Pod");"#);
        assert!(
            findings
                .iter()
                .any(|f| f.rule == "rhai/wrong-api-mode" && f.message.contains("`k8s::resource`")),
            "{findings:?}"
        );
    }

    #[test]
    fn shipped_scripts_call_module_functions_qualified() {
        // The render_lint scripts run on a restricted engine that registers no module.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts");
        let mut pending = vec![root.clone()];
        let mut bare = Vec::new();
        let mut checked = 0;
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(dir).expect("readable scripts directory") {
                let path = entry.expect("readable entry").path();
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_string();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rhai")
                    && !name.starts_with("render_lint")
                {
                    checked += 1;
                    let source = std::fs::read_to_string(&path).expect("readable script");
                    bare.extend(
                        findings_of(&path.to_string_lossy(), &source)
                            .into_iter()
                            .filter(|f| f.rule == "rhai/prefer-module")
                            .map(|f| format!("{}:{:?} {}", f.file.display(), f.line, f.message)),
                    );
                }
            }
        }
        assert!(
            checked > 100,
            "only {checked} scripts walked under {}",
            root.display()
        );
        assert!(
            bare.is_empty(),
            "bare calls in shipped scripts:\n{}",
            bare.join("\n")
        );
    }

    #[test]
    fn inline_disable_suppresses_prefer_module() {
        let findings = prefer_module_findings("log_info(\"x\"); // vynil-lint-disable rhai/prefer-module");
        assert!(
            findings.is_empty(),
            "the directive on the line suppresses: {findings:?}"
        );
    }

    #[test]
    fn k8s_resource_singular_kind_no_warning() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = r#"let s = k8s_resource("Secret", "ns").get("my-secret");"#;
        let findings = checker.check_file(&PathBuf::from("install.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/k8s-resource-plural"),
            "No warning expected for singular kind"
        );
    }

    #[test]
    fn context_namespace_access_in_system_package_warns() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = r"fn run(instance, context) {
    let replicas = if context.namespace.ha { 2 } else { 1 };
}";
        let findings = checker.check_file(&PathBuf::from("scripts/install.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/wrong-package-type"),
            "Expected rhai/wrong-package-type finding for context.namespace access in system package"
        );
    }

    #[test]
    fn context_tenant_access_in_system_package_warns() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = r"fn run(instance, context) {
    let name = context.tenant.name;
}";
        let findings = checker.check_file(&PathBuf::from("scripts/install.rhai"), source);

        assert!(
            findings.iter().any(|f| f.rule == "rhai/wrong-package-type"),
            "Expected rhai/wrong-package-type finding for context.tenant access in system package"
        );
    }

    #[test]
    fn context_cluster_access_in_system_package_no_warn() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = r"fn run(instance, context) {
    let replicas = if context.cluster.ha { 2 } else { 1 };
}";
        let findings = checker.check_file(&PathBuf::from("scripts/install.rhai"), source);

        assert!(
            !findings.iter().any(|f| f.rule == "rhai/wrong-package-type"),
            "context.cluster is valid in system packages, should not warn"
        );
    }

    /// Colonne 1-based (en caractères) du premier `token` de la `line` (1-based) de `source`.
    fn column_of(source: &str, line: usize, token: &str) -> usize {
        let text = source.lines().nth(line - 1).expect("la ligne doit exister");
        text.find(token).expect("le token doit être sur la ligne") + 1
    }

    /// Scenario : rhai findings carry line and column.
    ///
    /// Une source avec, sur des lignes distinctes et indentées, un `import` non
    /// résolu, une référence à une variable non déclarée et un `return` suivi
    /// d'une instruction : `rhai/unresolved-import`, `rhai/undefined-variable`
    /// et `rhai/dead-code` portent la ligne et la colonne 1-based de l'élément
    /// fautif.
    #[test]
    fn rhai_findings_carry_line_and_column() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "\
// commentaire
    import \"nonexistent_mod\" as m;
fn helper() {
    let z = undefined_ref;
}
return;
    let dead_stmt = 1;
";

        let findings = checker.check_file(&PathBuf::from("scripts/test.rhai"), source);

        let import = findings
            .iter()
            .find(|f| f.rule == "rhai/unresolved-import")
            .expect("rhai/unresolved-import attendu");
        assert_eq!(import.line, Some(2), "import : ligne 2 attendue, got {import:?}");
        assert_eq!(
            import.column,
            Some(column_of(source, 2, "import")),
            "import : colonne de l'instruction `import` attendue, got {import:?}"
        );

        let undefined = findings
            .iter()
            .find(|f| f.rule == "rhai/undefined-variable")
            .expect("rhai/undefined-variable attendu");
        assert_eq!(
            undefined.line,
            Some(4),
            "undefined-variable : ligne 4 attendue, got {undefined:?}"
        );
        assert_eq!(
            undefined.column,
            Some(column_of(source, 4, "undefined_ref")),
            "undefined-variable : colonne de la première référence attendue, got {undefined:?}"
        );

        let dead = findings
            .iter()
            .find(|f| f.rule == "rhai/dead-code")
            .expect("rhai/dead-code attendu");
        // L'instruction morte (`let dead_stmt = 1;`) est la ligne 7 ; le `return`
        // qui la rend morte est la ligne 6. La règle vise l'instruction morte.
        assert_eq!(dead.line, Some(7), "dead-code : ligne 7 attendue, got {dead:?}");
        assert_eq!(
            dead.column,
            Some(column_of(source, 7, "let")),
            "dead-code : colonne de l'instruction morte attendue, got {dead:?}"
        );
    }

    /// Scenario : dead-code pointe le début de l'instruction.
    ///
    /// Après un `return;`, sur des lignes distinctes et indentées, `y = 2;`,
    /// `y + y;`, `y += 1;`, `y.len();` et `!y;` : chaque `rhai/dead-code`
    /// porte la colonne 1-based du premier caractère de l'instruction — pas
    /// celle de l'opérateur d'affectation ni celle de l'opérateur binaire.
    #[test]
    fn dead_code_pointe_le_debut_de_l_instruction() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "\
return;
    y = 2;
    y + y;
    y += 1;
    y.len();
    !y;
";

        let findings = checker.check_file(&PathBuf::from("scripts/test.rhai"), source);

        let dead: Vec<_> = findings.iter().filter(|f| f.rule == "rhai/dead-code").collect();
        assert_eq!(dead.len(), 5, "cinq instructions mortes attendues, got {dead:?}");

        let expected: [(usize, &str); 5] = [(2, "y"), (3, "y"), (4, "y"), (5, "y"), (6, "!")];
        for (finding, (line, token)) in dead.iter().zip(expected) {
            assert_eq!(
                finding.line,
                Some(line),
                "dead-code : ligne {line} attendue, got {finding:?}"
            );
            assert_eq!(
                finding.column,
                Some(column_of(source, line, token)),
                "dead-code : colonne du premier caractère de l'instruction attendue, got {finding:?}"
            );
        }
    }

    /// Scenario : dead-code pointe le début d'un `in` et d'un appel qualifié.
    ///
    /// Après un `return;`, indentées, `y in a;`, `y !in a;`, `m::f(y);`,
    /// `m::g();`, `m::get().apply();`, `m::list()[0];`, `x == 1 && y == 2;`,
    /// `x > 0 || ready;` et `x + y ?? z;` : rhai compile `y in a` en
    /// `contains(a, y)` — l'opérande gauche n'est pas le premier argument —,
    /// un appel qualifié porte son espace de noms séparément, et Dot/Index/
    /// And/Or/Coalesce peuvent reprendre la position brute d'un élément
    /// imbriqué ; chaque `rhai/dead-code` porte néanmoins la colonne 1-based
    /// du premier caractère de l'instruction.
    #[test]
    fn dead_code_pointe_le_debut_dun_in_et_dun_appel_qualifie() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "\
return;
    y in a;
    y !in a;
    m::f(y);
    m::g();
    m::get().apply();
    m::list()[0];
    x == 1 && y == 2;
    x > 0 || ready;
    x + y ?? z;
";

        let findings = checker.check_file(&PathBuf::from("scripts/test.rhai"), source);

        let dead: Vec<_> = findings.iter().filter(|f| f.rule == "rhai/dead-code").collect();
        assert_eq!(dead.len(), 9, "neuf instructions mortes attendues, got {dead:?}");

        let expected: [(usize, &str); 9] = [
            (2, "y"),
            (3, "y"),
            (4, "m"),
            (5, "m"),
            (6, "m"),
            (7, "m"),
            (8, "x"),
            (9, "x"),
            (10, "x"),
        ];
        for (finding, (line, token)) in dead.iter().zip(expected) {
            assert_eq!(
                finding.line,
                Some(line),
                "dead-code : ligne {line} attendue, got {finding:?}"
            );
            assert_eq!(
                finding.column,
                Some(column_of(source, line, token)),
                "dead-code : colonne du premier caractère de l'instruction attendue, got {finding:?}"
            );
        }
    }

    /// Scenario : les findings de fonction pointent le mot-clé fn.
    ///
    /// Un `fn helper_unused(p)` jamais appelée dont l'accolade ouvrante est à la
    /// ligne suivante, avec un commentaire `// fn helper_unused(` entre les deux :
    /// `rhai/unused-parameter` (via `check_file`) et `rhai/unused-function` (via
    /// `finalize`) portent la ligne et la colonne du `fn`, pas celles du bloc de
    /// corps. Et avec `// vynil-lint-disable rhai/unused-function` en fin de ligne
    /// du `fn`, le finding est retiré par `apply_inline_disables` — ce que la
    /// position du bloc de corps laissait échapper (directive et finding alors sur
    /// des lignes différentes).
    #[test]
    fn les_findings_de_fonction_pointent_le_mot_cle_fn() {
        use crate::linting::LintResultCollector;

        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();

        let source = "\
    fn helper_unused(p)
    // fn helper_unused(
    {
        42
    }
";
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);
        let findings = checker.check_file(&PathBuf::from("scripts/test.rhai"), source);

        let param = findings
            .iter()
            .find(|f| f.rule == "rhai/unused-parameter")
            .expect("rhai/unused-parameter attendu pour le paramètre `p`");
        assert_eq!(
            param.line,
            Some(1),
            "unused-parameter : ligne du `fn` attendue, got {param:?}"
        );
        assert_eq!(
            param.column,
            Some(column_of(source, 1, "fn")),
            "unused-parameter : colonne du `fn` attendue, got {param:?}"
        );

        let finalized = checker.finalize();
        let unused = finalized
            .iter()
            .find(|f| f.rule == "rhai/unused-function" && f.message.contains("helper_unused"))
            .expect("rhai/unused-function attendu pour `helper_unused`");
        assert_eq!(
            unused.line,
            Some(1),
            "unused-function : ligne du `fn` attendue, got {unused:?}"
        );
        assert_eq!(
            unused.column,
            Some(column_of(source, 1, "fn")),
            "unused-function : colonne du `fn` attendue, got {unused:?}"
        );

        // Directive en fin de ligne du `fn` : le finding doit être retiré par le
        // collecteur, dont la suppression se juge sur `finding.line`.
        let source_with_directive = "\
    fn helper_unused(p) // vynil-lint-disable rhai/unused-function
    // fn helper_unused(
    {
        42
    }
";
        let mut directive_checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);
        let mut collector = LintResultCollector::new();
        collector
            .extend(directive_checker.check_file(&PathBuf::from("scripts/test.rhai"), source_with_directive));
        collector.extend(directive_checker.finalize());
        collector.apply_inline_disables(|_| Some(source_with_directive.to_string()));
        let report = collector.to_text(LintLevel::Warn);
        assert!(
            !report.contains("rhai/unused-function"),
            "la directive en fin de ligne du `fn` doit retirer le finding : {report}"
        );
        assert!(
            report.contains("rhai/unused-parameter"),
            "la directive ne nomme que rhai/unused-function : {report}"
        );
    }

    /// Scenario : le fn est cherché hors commentaires et chaînes.
    ///
    /// Des fonctions jamais appelées dont l'accolade ouvrante est à la ligne
    /// suivante : une chaîne `"http://x"` devant le mot-clé sur sa ligne, un
    /// commentaire bloc `/* fn nom( */` sur la même ligne, ou un bloc
    /// multi-lignes (ici imbriqué) sur les lignes intermédiaires — chaque
    /// `rhai/unused-function` porte la ligne et la colonne du vrai `fn`, pas
    /// celles d'un commentaire ou d'une chaîne.
    #[test]
    fn le_fn_est_cherche_hors_commentaires_et_chaines() {
        let base_dir = get_fixture_dir("rhai-checks");
        let pkg = read_package_yaml(&base_dir.join("package.yaml")).expect("Failed to load package");
        let config = LintConfig::default();
        let mut checker = RhaiChecker::new(&base_dir, &base_dir, None, &pkg, &config);

        let source = "\
\"http://x\"; fn helper_str(p)
/* fn helper_str( */
{
    42
}
fn helper_block(p)
/* fn helper_block(
   toujours dedans /* imbriqué */
   fn helper_block( */
{
    42
}
fn helper_nested(p)
/* /* */ fn helper_nested( */
{
    42
}
";

        checker.check_file(&PathBuf::from("scripts/test.rhai"), source);
        let finalized = checker.finalize();

        // (nom, ligne, colonne du `fn`), lignes numérotées sur `source`.
        let expected: [(&str, usize, usize); 3] = [
            ("helper_str", 1, 13),
            ("helper_block", 6, 1),
            ("helper_nested", 13, 1),
        ];
        for (name, line, column) in expected {
            let finding = finalized
                .iter()
                .find(|f| f.rule == "rhai/unused-function" && f.message.contains(name))
                .unwrap_or_else(|| panic!("rhai/unused-function attendu pour `{name}` : {finalized:?}"));
            assert_eq!(
                finding.line,
                Some(line),
                "`{name}` : ligne du `fn` attendue, got {finding:?}"
            );
            assert_eq!(
                finding.column,
                Some(column),
                "`{name}` : colonne du `fn` attendue, got {finding:?}"
            );
        }
    }
}
