use oxc::allocator::Allocator;
use oxc::ast::ast::{
    ArrowFunctionExpression, AwaitExpression, ForOfStatement, Function, Program, Statement,
    VariableDeclaration, VariableDeclarationKind,
};
use oxc::ast_visit::{Visit, walk};
use oxc::codegen::{Codegen, CodegenOptions, CommentOptions};
use oxc::diagnostics::{GraphicalReportHandler, GraphicalTheme, NamedSource, OxcDiagnostic};
use oxc::isolated_declarations::{
    IsolatedDeclarations, IsolatedDeclarationsOptions as OxcIsolatedDeclarationsOptions,
};
use oxc::parser::Parser;
use oxc::semantic::SemanticBuilder;
use oxc::span::{GetSpan, SourceType, Span};
use oxc::syntax::{module_record::ModuleRecord, scope::ScopeFlags};
use oxc::transformer::{
    CompilerAssumptions, DecoratorOptions, EnvOptions, HelperLoaderOptions, JsxOptions, JsxRuntime,
    Module, RewriteExtensionsMode, TransformOptions, Transformer, TypeScriptOptions,
};
use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

#[derive(Default)]
struct Options {
    emit_js: bool,
    emit_dts: bool,
    source_maps: bool,
    inline_source_maps: bool,
    declaration_maps: bool,
    source_root: Option<String>,
    // Used as the base for map sources when source_root changes how consumers resolve them.
    source_root_dir: Option<PathBuf>,
    remove_comments: bool,
    jsx: JsxRuntime,
    rewrite_extensions: bool,
    env: Option<EnvOptions>,
    helpers_module: Option<String>,
    module: Module,
    jsx_import_source: Option<String>,
    jsx_pragma: Option<String>,
    jsx_pragma_frag: Option<String>,
    use_define_for_class_fields: bool,
    strip_internal: bool,
    only_remove_type_imports: bool,
    experimental_decorators: bool,
    emit_decorator_metadata: bool,
    no_strict_null_checks: bool,
}

struct Entry {
    src: String,
    js_out: Option<String>,
    dts_out: Option<String>,
}

const PRIVATE_INPUT_ROOT: &str = "../../inputs";

fn worker_input_root(args: &[String]) -> Result<Option<&'static Path>, &'static str> {
    if !args.iter().any(|arg| arg == "--persistent_worker") {
        return Ok(None);
    }
    if args.len() == 2
        && args[0] == "--private-input-root=../../inputs"
        && args[1] == "--persistent_worker"
    {
        return Ok(Some(Path::new(PRIVATE_INPUT_ROOT)));
    }
    Err("worker startup requires --private-input-root=../../inputs --persistent_worker")
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match worker_input_root(&args) {
        Ok(Some(root)) => {
            if let Err(error) =
                serve_worker(&mut io::stdin().lock(), &mut io::stdout().lock(), root)
            {
                eprintln!("error: worker protocol: {error}");
                std::process::exit(1);
            }
        }
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
        Ok(None) => {
            if let Err(errors) = run(args.into_iter()) {
                for error in &errors {
                    eprintln!("{error}");
                }
                std::process::exit(1);
            }
        }
    }
}

fn required_flag_value(
    args: &mut impl Iterator<Item = String>,
    flag: &str,
    what: &str,
) -> Result<String, Vec<String>> {
    args.next()
        .ok_or_else(|| vec![format!("error: {flag} requires {what}")])
}

fn run(args: impl Iterator<Item = String>) -> Result<(), Vec<String>> {
    let args = expand_one_shot_flagfile(args)?;
    let Cli {
        options,
        cpus,
        manifest_path,
        positional,
    } = parse_args(args.into_iter())?;
    let entries = load_entries(&options, manifest_path, positional, None, None)?;
    transpile_and_write_entries(&options, cpus, &entries)
}

fn expand_one_shot_flagfile(
    args: impl Iterator<Item = String>,
) -> Result<Vec<String>, Vec<String>> {
    let args: Vec<String> = args.collect();
    if args.len() != 1 || !args[0].starts_with('@') {
        return Ok(args);
    }
    let path = &args[0][1..];
    let bytes = read_bounded_input(Path::new(path), MAX_MANIFEST_BYTES)
        .map_err(|e| vec![format!("error: cannot read flagfile {path}: {e}")])?
        .ok_or_else(|| vec![format!("error: flagfile {path} exceeds 4 MiB")])?;
    let content = String::from_utf8(bytes)
        .map_err(|e| vec![format!("error: cannot read flagfile {path}: {e}")])?;
    Ok(content.lines().map(str::to_string).collect())
}

const SUPPORTED_TARGETS: [&str; 14] = [
    "es6", "es2015", "es2016", "es2017", "es2018", "es2019", "es2020", "es2021", "es2022",
    "es2023", "es2024", "es2025", "es2026", "esnext",
];

struct Cli {
    options: Options,
    cpus: usize,
    manifest_path: Option<String>,
    positional: Vec<String>,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Cli, Vec<String>> {
    let mut cli = Cli {
        options: Options::default(),
        cpus: 1,
        manifest_path: None,
        positional: Vec::new(),
    };

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => {
                cli.positional.extend(args);
                break;
            }
            "--emit-js" => cli.options.emit_js = true,
            "--emit-dts" => cli.options.emit_dts = true,
            "--source-maps" => cli.options.source_maps = true,
            "--inline-source-maps" => cli.options.inline_source_maps = true,
            "--declaration-maps" => cli.options.declaration_maps = true,
            "--source-root" => {
                cli.options.source_root = Some(required_flag_value(&mut args, &arg, "a value")?);
            }
            "--source-root-dir" => {
                cli.options.source_root_dir = Some(PathBuf::from(required_flag_value(
                    &mut args,
                    &arg,
                    "a directory path",
                )?));
            }
            "--remove-comments" => cli.options.remove_comments = true,
            "--cpus" => {
                let value = required_flag_value(&mut args, &arg, "a positive integer")?;
                cli.cpus = value
                    .parse()
                    .ok()
                    .filter(|cpus: &usize| *cpus > 0)
                    .ok_or_else(|| {
                        vec![format!(
                            "error: --cpus must be a positive integer, got \"{value}\""
                        )]
                    })?;
            }
            "--jsx" => {
                let value = required_flag_value(&mut args, &arg, "a value")?;
                cli.options.jsx = match value.as_str() {
                    "automatic" => JsxRuntime::Automatic,
                    "classic" => JsxRuntime::Classic,
                    _ => {
                        return Err(vec![format!(
                            "error: unsupported --jsx \"{value}\": expected \"automatic\" or \"classic\""
                        )]);
                    }
                };
            }
            "--jsx-import-source" => {
                cli.options.jsx_import_source =
                    Some(required_flag_value(&mut args, &arg, "a value")?);
            }
            "--jsx-pragma" => {
                cli.options.jsx_pragma = Some(required_flag_value(&mut args, &arg, "a value")?);
            }
            "--jsx-pragma-frag" => {
                cli.options.jsx_pragma_frag =
                    Some(required_flag_value(&mut args, &arg, "a value")?);
            }
            "--rewrite-extensions" => cli.options.rewrite_extensions = true,
            "--use-define-for-class-fields" => cli.options.use_define_for_class_fields = true,
            "--strip-internal" => cli.options.strip_internal = true,
            "--only-remove-type-imports" => cli.options.only_remove_type_imports = true,
            "--experimental-decorators" => cli.options.experimental_decorators = true,
            "--emit-decorator-metadata" => cli.options.emit_decorator_metadata = true,
            "--no-strict-null-checks" => cli.options.no_strict_null_checks = true,
            "--target" => {
                let target = required_flag_value(&mut args, &arg, "a value")?;
                // Repeats the Bazel rule's attr allowlist: only whole ES versions that oxc can
                // fully downlevel to. Rejects es5 (oxc cannot fully downlevel ES2015 syntax) and
                // engine/browserslist targets, which EnvOptions::from_target would accept.
                if !SUPPORTED_TARGETS.contains(&target.as_str()) {
                    return Err(vec![format!(
                        "error: unsupported --target \"{target}\": expected es6, es2015..es2026, or esnext"
                    )]);
                }
                cli.options.env =
                    Some(EnvOptions::from_target(&target).expect("allowlisted target"));
            }
            "--helpers-module" => {
                cli.options.helpers_module = Some(required_flag_value(&mut args, &arg, "a value")?);
            }
            "--module" => {
                let value = required_flag_value(&mut args, &arg, "a value")?;
                cli.options.module = match value.as_str() {
                    "preserve" => Module::Preserve,
                    "esm" => Module::Esm,
                    "commonjs" => Module::CommonJS,
                    _ => {
                        return Err(vec![format!(
                            "error: unsupported --module \"{value}\": expected \"preserve\", \"esm\", or \"commonjs\""
                        )]);
                    }
                };
            }
            "--manifest" => {
                cli.manifest_path = Some(required_flag_value(&mut args, &arg, "a file path")?);
            }
            _ if arg.starts_with("--") => {
                return Err(vec![format!("error: unknown flag \"{arg}\"")]);
            }
            _ => cli.positional.push(arg),
        }
    }

    if cli.options.jsx_import_source.is_some() && cli.options.jsx != JsxRuntime::Automatic {
        return Err(vec![
            "error: --jsx-import-source requires --jsx automatic".to_string(),
        ]);
    }

    if (cli.options.jsx_pragma.is_some() || cli.options.jsx_pragma_frag.is_some())
        && cli.options.jsx != JsxRuntime::Classic
    {
        return Err(vec![
            "error: --jsx-pragma and --jsx-pragma-frag require --jsx classic".to_string(),
        ]);
    }

    if cli.options.emit_decorator_metadata && !cli.options.experimental_decorators {
        return Err(vec![
            "error: --emit-decorator-metadata requires --experimental-decorators".to_string(),
        ]);
    }

    if !cli.options.emit_js && !cli.options.emit_dts {
        return Err(vec![
            "error: at least one of --emit-js or --emit-dts is required".to_string(),
        ]);
    }

    if cli.options.declaration_maps && !cli.options.emit_dts {
        return Err(vec![
            "error: --declaration-maps requires --emit-dts".to_string(),
        ]);
    }

    if cli.options.source_maps && cli.options.inline_source_maps {
        return Err(vec![
            "error: --source-maps and --inline-source-maps are mutually exclusive".to_string(),
        ]);
    }

    if cli.options.source_root.is_some()
        && !(cli.options.source_maps
            || cli.options.inline_source_maps
            || cli.options.declaration_maps)
    {
        return Err(vec![
            "error: --source-root requires --source-maps, --inline-source-maps, or --declaration-maps"
                .to_string(),
        ]);
    }

    if cli.options.source_root_dir.is_some() && cli.options.source_root.is_none() {
        return Err(vec![
            "error: --source-root-dir requires --source-root".to_string(),
        ]);
    }

    Ok(cli)
}

// Manifest entries contain a source followed by the enabled output paths. Empty paths skip output.
fn load_entries(
    options: &Options,
    manifest_path: Option<String>,
    positional: Vec<String>,
    input_root: Option<&Path>,
    manifest_content: Option<String>,
) -> Result<Vec<Entry>, Vec<String>> {
    let entry_width = 1 + options.emit_js as usize + options.emit_dts as usize;

    let lines: Vec<String> = if let Some(path) = manifest_path {
        let content = match manifest_content {
            Some(content) => content,
            None => fs::read_to_string(input_path(input_root, &path))
                .map_err(|e| vec![format!("error: cannot read manifest {path}: {e}")])?,
        };
        content.lines().map(str::to_string).collect()
    } else {
        positional
    };

    if !lines.len().is_multiple_of(entry_width) {
        return Err(vec![format!(
            "error: expected entries of {entry_width} lines (src followed by output paths), got {} lines",
            lines.len()
        )]);
    }

    let mut lines = lines.into_iter();
    let mut entries = Vec::new();
    while let Some(src) = lines.next() {
        let mut output = |emit: bool| {
            emit.then(|| lines.next().unwrap())
                .filter(|out| !out.is_empty())
        };
        let js_out = output(options.emit_js);
        let dts_out = output(options.emit_dts);
        entries.push(Entry {
            src,
            js_out,
            dts_out,
        });
    }
    Ok(entries)
}

fn input_path(root: Option<&Path>, logical_path: &str) -> PathBuf {
    match root {
        Some(root) => root.join(logical_path),
        None => PathBuf::from(logical_path),
    }
}

// Keep processing after failures and return errors in manifest order.
fn transpile_and_write_entries(
    options: &Options,
    cpus: usize,
    entries: &[Entry],
) -> Result<(), Vec<String>> {
    let transform_options = build_transform_options(options);
    let next = AtomicUsize::new(0);
    let mut errors: Vec<(usize, Vec<String>)> = thread::scope(|scope| {
        let workers: Vec<_> = (0..cpus.min(entries.len()))
            .map(|_| {
                scope.spawn(|| {
                    let mut worker = Worker {
                        options,
                        transform_options: &transform_options,
                        input_root: None,
                        allocator: Allocator::default(),
                    };
                    let mut errors = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(entry) = entries.get(i) else {
                            break errors;
                        };
                        let entry_errors = worker.transpile_and_write_entry(entry);
                        if !entry_errors.is_empty() {
                            errors.push((i, entry_errors));
                        }
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    errors.sort_by_key(|(i, _)| *i);

    let all_errors: Vec<String> = errors.into_iter().flat_map(|(_, e)| e).collect();
    if all_errors.is_empty() {
        Ok(())
    } else {
        Err(all_errors)
    }
}

// Records --source-root in a codegen map. A macro rather than a function: the map type is not
// re-exported by the oxc facade, so it is rebuilt from its parts through inference, not named.
macro_rules! with_source_root {
    ($map:expr, $options:expr) => {{
        let mut map = $map;
        if let Some(root) = &$options.source_root {
            if let Some(m) = map.take() {
                let mut parts = m.into_parts();
                parts.source_root = Some(std::borrow::Cow::Owned(root.clone()));
                map = Some(parts.into());
            }
        }
        map
    }};
}

// Per-thread transpile state: the arena is reset between files instead of reallocated.
struct Worker<'a> {
    options: &'a Options,
    transform_options: &'a TransformOptions,
    input_root: Option<&'a Path>,
    allocator: Allocator,
}

impl Worker<'_> {
    fn transpile_and_write_entry(&mut self, entry: &Entry) -> Vec<String> {
        let outputs = match self.transpile_entry(entry) {
            Ok(outputs) => outputs,
            Err(errors) => return errors,
        };

        let mut errors = Vec::new();
        if let (Some(js_out), Some(code)) = (&entry.js_out, outputs.js_code) {
            let map = outputs.js_map.map(|map| {
                if self.options.inline_source_maps {
                    SourceMapOutput::Inline(map)
                } else {
                    SourceMapOutput::File(map)
                }
            });
            if let Err(e) = write_output(js_out, &code, map.as_ref()) {
                errors.push(format!("error: cannot write {js_out}: {e}"));
            }
        }
        if let (Some(dts_out), Some(code)) = (&entry.dts_out, outputs.dts_code) {
            let map = outputs.dts_map.map(SourceMapOutput::File);
            if let Err(e) = write_output(dts_out, &code, map.as_ref()) {
                errors.push(format!("error: cannot write {dts_out}: {e}"));
            }
        }
        errors
    }

    fn transpile_entry(&mut self, entry: &Entry) -> Result<Outputs, Vec<String>> {
        if is_declaration_file(&entry.src) {
            return Err(vec![format!(
                "error: declaration file \"{}\" produces no outputs and cannot be a transpile entry",
                entry.src
            )]);
        }
        let content = match fs::read_to_string(input_path(self.input_root, &entry.src)) {
            Ok(content) => content,
            Err(e) => return Err(vec![format!("error: cannot read {}: {e}", entry.src)]),
        };
        self.transpile_entry_with_content(entry, &content)
    }

    fn transpile_entry_with_content(
        &mut self,
        entry: &Entry,
        content: &str,
    ) -> Result<Outputs, Vec<String>> {
        // Declaration files have nothing to transpile and, matching tsc, are never emitted.
        if is_declaration_file(&entry.src) {
            return Err(vec![format!(
                "error: declaration file \"{}\" produces no outputs and cannot be a transpile entry",
                entry.src
            )]);
        }

        // sourceRoot makes consumers resolve sources relative to a different base.
        let map_source = |out: &Option<String>| {
            if let Some(root_dir) = &self.options.source_root_dir {
                return path_relative_to(Path::new(&entry.src), root_dir);
            }
            out.as_deref()
                .and_then(|out| Path::new(out).parent())
                .map(|out_dir| path_relative_to(Path::new(&entry.src), out_dir))
                .unwrap_or_else(|| PathBuf::from(&entry.src))
        };
        let js_map_source = map_source(&entry.js_out);
        let dts_map_source = map_source(&entry.dts_out);
        self.transpile_source(
            &entry.src,
            content,
            entry.js_out.is_some(),
            entry.dts_out.is_some(),
            &js_map_source,
            &dts_map_source,
        )
    }

    // Emit declarations before the transformer mutates the shared AST.
    fn transpile_source(
        &mut self,
        filename: &str,
        source_text: &str,
        emit_js: bool,
        emit_dts: bool,
        js_map_source: &Path,
        dts_map_source: &Path,
    ) -> Result<Outputs, Vec<String>> {
        // Every source is parsed as TypeScript, including plain .js/.jsx: one pipeline for all inputs.
        let source_type = SourceType::from_path(filename)
            .unwrap_or_default()
            .with_typescript(true);

        self.allocator.reset();
        let allocator = &self.allocator;
        let mut parser_ret = Parser::new(allocator, source_text, source_type).parse();
        check_diagnostics(filename, source_text, parser_ret.diagnostics)?;

        let mut outputs = Outputs::default();

        if emit_dts {
            let decl_ret = IsolatedDeclarations::new(
                allocator,
                OxcIsolatedDeclarationsOptions {
                    strip_internal: self.options.strip_internal,
                },
            )
            .build(&parser_ret.program);
            check_diagnostics(filename, source_text, decl_ret.diagnostics)?;
            let codegen_ret = Codegen::new()
                .with_options(build_codegen_options(
                    self.options,
                    self.options
                        .declaration_maps
                        .then(|| dts_map_source.to_path_buf()),
                ))
                .build(&decl_ret.program);
            outputs.dts_code = Some(codegen_ret.code);
            outputs.dts_map =
                with_source_root!(codegen_ret.map, self.options).map(|m| m.to_json_string());
        }

        if emit_js {
            // Pre-evaluation prevents reverse mappings for string enum members.
            let semantic_ret = SemanticBuilder::new_compiler()
                .with_enum_eval(true)
                .with_excess_capacity(2.0)
                .build(&parser_ret.program);
            let semantic_diagnostics = semantic_ret.diagnostics;
            let scoping = semantic_ret.semantic.into_scoping();

            let transformer_ret =
                Transformer::new(allocator, Path::new(filename), self.transform_options)
                    .build_with_scoping(scoping, &mut parser_ret.program);
            let diagnostics = semantic_diagnostics
                .into_iter()
                .chain(transformer_ret.diagnostics);
            check_diagnostics(filename, source_text, diagnostics)?;

            if self.options.module.is_commonjs() {
                // The transformer may leave `export {}` after erasing type-only module syntax.
                parser_ret
                    .program
                    .body
                    .retain(|stmt| !is_empty_export(stmt));
                let diagnostics =
                    commonjs_diagnostics(&parser_ret.program, &parser_ret.module_record);
                check_diagnostics(filename, source_text, diagnostics)?;
            }

            let codegen_ret = Codegen::new()
                .with_options(build_codegen_options(
                    self.options,
                    (self.options.source_maps || self.options.inline_source_maps)
                        .then(|| js_map_source.to_path_buf()),
                ))
                .build(&parser_ret.program);

            outputs.js_code = Some(codegen_ret.code);
            let map = with_source_root!(codegen_ret.map, self.options);
            outputs.js_map = map.map(|map| {
                if self.options.inline_source_maps {
                    map.to_data_url()
                } else {
                    map.to_json_string()
                }
            });
        }

        Ok(outputs)
    }
}

enum SourceMapOutput {
    File(String),
    Inline(String),
}

fn write_output(path: &str, code: &str, map: Option<&SourceMapOutput>) -> std::io::Result<()> {
    let out = Path::new(path);
    let mut file = fs::File::create(out)?;
    file.write_all(code.as_bytes())?;
    if let Some(map) = map {
        if !code.ends_with('\n') {
            file.write_all(b"\n")?;
        }
        match map {
            SourceMapOutput::File(json) => {
                write!(
                    file,
                    "//# sourceMappingURL={}.map",
                    out.file_name().unwrap().to_string_lossy()
                )?;
                fs::write(format!("{path}.map"), json)?;
            }
            SourceMapOutput::Inline(url) => write!(file, "//# sourceMappingURL={url}")?,
        }
    }
    Ok(())
}

fn render_output(path: &str, code: &str, map: Option<&SourceMapOutput>) -> Vec<u8> {
    let mut bytes = code.as_bytes().to_vec();
    if let Some(map) = map {
        if !code.ends_with('\n') {
            bytes.push(b'\n');
        }
        let url = match map {
            SourceMapOutput::File(_) => format!(
                "//# sourceMappingURL={}.map",
                Path::new(path).file_name().unwrap().to_string_lossy()
            ),
            SourceMapOutput::Inline(url) => format!("//# sourceMappingURL={url}"),
        };
        bytes.extend_from_slice(url.as_bytes());
    }
    bytes
}

const MAX_WARM_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;
const MAX_WARM_MANIFEST_BYTES: usize = 128 * 1024;
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_SOURCE_BYTES: usize = 1024 * 1024;
const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_INLINE_BYTES: usize = 1024 * 1024;
const MAX_OUTPUTS: usize = 256;
const MAX_WORKER_CPUS: usize = 16;

struct WorkRequest {
    arguments: Vec<String>,
    inputs: HashSet<String>,
    request_id: i32,
}

fn read_varint(bytes: &[u8], offset: &mut usize) -> Result<u64, String> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *bytes.get(*offset).ok_or("truncated protobuf varint")?;
        *offset += 1;
        if shift == 63 && byte > 1 || shift > 63 {
            return Err("protobuf varint overflow".to_string());
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err("protobuf varint overflow".to_string())
}

fn read_frame(input: &mut impl Read) -> Result<Option<Vec<u8>>, String> {
    let mut first = [0];
    loop {
        match input.read(&mut first) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    let mut length = vec![first[0]];
    while length.last().unwrap() & 0x80 != 0 {
        if length.len() == 10 {
            return Err("protobuf frame length overflow".to_string());
        }
        let mut byte = [0];
        input.read_exact(&mut byte).map_err(|e| e.to_string())?;
        length.push(byte[0]);
    }
    let size = read_varint(&length, &mut 0)?;
    if size > MAX_REQUEST_BYTES as u64 {
        return Err("worker request exceeds 64 MiB".to_string());
    }
    let mut frame = vec![0; size as usize];
    input.read_exact(&mut frame).map_err(|e| e.to_string())?;
    Ok(Some(frame))
}

fn read_bytes<'a>(frame: &'a [u8], offset: &mut usize) -> Result<&'a [u8], String> {
    let size = read_varint(frame, offset)?;
    let end = offset
        .checked_add(usize::try_from(size).map_err(|_| "protobuf field too large")?)
        .ok_or("protobuf field too large")?;
    let bytes = frame.get(*offset..end).ok_or("truncated protobuf bytes")?;
    *offset = end;
    Ok(bytes)
}

fn read_string(frame: &[u8], offset: &mut usize) -> Result<String, String> {
    std::str::from_utf8(read_bytes(frame, offset)?)
        .map(str::to_string)
        .map_err(|_| "invalid UTF-8 protobuf string".to_string())
}

fn normalized_input_path(path: &str) -> bool {
    let original = Path::new(path);
    !path.is_empty()
        && !path.contains('\\')
        && !path.contains('\0')
        && original
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        && original.components().collect::<PathBuf>().to_str() == Some(path)
}

fn parse_input(frame: &[u8]) -> Result<String, String> {
    let mut path = None;
    let mut seen_digest = false;
    let mut offset = 0;
    while offset < frame.len() {
        let key = read_varint(frame, &mut offset)?;
        match key {
            10 if path.is_none() => path = Some(read_string(frame, &mut offset)?),
            18 if !seen_digest => {
                read_bytes(frame, &mut offset)?; // Digest is opaque; Bazel may leave it empty.
                seen_digest = true;
            }
            10 | 18 => return Err("duplicate Input field".to_string()),
            _ => return Err(format!("unsupported Input field/wire key {key}")),
        }
    }
    let path = path.ok_or("Input missing path")?;
    if !normalized_input_path(&path) {
        return Err(format!("invalid Input path {path:?}"));
    }
    Ok(path)
}

fn parse_request(frame: &[u8]) -> Result<WorkRequest, String> {
    let mut request = WorkRequest {
        arguments: Vec::new(),
        inputs: HashSet::new(),
        request_id: 0,
    };
    let mut seen_id = false;
    let mut seen_cancel = false;
    let mut seen_verbosity = false;
    let mut offset = 0;
    while offset < frame.len() {
        let key = read_varint(frame, &mut offset)?;
        match key {
            10 => request.arguments.push(read_string(frame, &mut offset)?),
            18 => {
                let path = parse_input(read_bytes(frame, &mut offset)?)?;
                if !request.inputs.insert(path.clone()) {
                    return Err(format!("duplicate Input path {path:?}"));
                }
            }
            24 if !seen_id => {
                let raw = read_varint(frame, &mut offset)?;
                let id = raw as i32;
                if raw != id as i64 as u64 && raw != id as u32 as u64 {
                    return Err("request_id is not an int32".to_string());
                }
                request.request_id = id;
                seen_id = true;
            }
            24 => return Err("duplicate request_id".to_string()),
            32 if !seen_cancel => {
                seen_cancel = true;
                if read_varint(frame, &mut offset)? != 0 {
                    return Err("cancel requests are unsupported".to_string());
                }
            }
            32 => return Err("duplicate cancel".to_string()),
            40 if !seen_verbosity => {
                seen_verbosity = true;
                let raw = read_varint(frame, &mut offset)?;
                let verbosity = raw as i32;
                if raw != verbosity as i64 as u64 && raw != verbosity as u32 as u64 {
                    return Err("verbosity is not an int32".to_string());
                }
            }
            40 => return Err("duplicate verbosity".to_string()),
            _ => return Err(format!("unsupported WorkRequest field/wire key {key}")),
        }
    }
    Ok(request)
}

fn put_varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn put_bytes(field: u8, bytes: &[u8], out: &mut Vec<u8>) {
    out.push(field << 3 | 2);
    put_varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

fn varint_len(mut value: usize) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        len += 1;
        value >>= 7;
    }
    len
}

const INLINE_OUTPUT_TOO_LARGE: &str = "error: inline_output exceeds 1 MiB";

#[derive(Debug, PartialEq, Eq)]
enum WorkerError {
    Failure(Vec<String>),
    UnsupportedConfig,
    OutputTooLarge,
}

impl From<Vec<String>> for WorkerError {
    fn from(errors: Vec<String>) -> Self {
        Self::Failure(errors)
    }
}

fn add_inline_output(inline: &mut Vec<u8>, path: &str, content: &[u8]) -> Result<(), Vec<String>> {
    let entry_len =
        1 + varint_len(path.len()) + path.len() + 1 + varint_len(content.len()) + content.len();
    if inline.len() + 1 + varint_len(entry_len) + entry_len > MAX_INLINE_BYTES {
        return Err(vec![INLINE_OUTPUT_TOO_LARGE.to_string()]);
    }
    inline.push(10);
    put_varint(entry_len as u64, inline);
    put_bytes(1, path.as_bytes(), inline);
    put_bytes(2, content, inline);
    Ok(())
}

fn reserve_inline_output(
    buffered: &AtomicUsize,
    path: &str,
    content_len: usize,
) -> Result<(), WorkerError> {
    let entry_len = path
        .len()
        .checked_add(content_len)
        .and_then(|n| n.checked_add(2 + varint_len(path.len()) + varint_len(content_len)))
        .ok_or(WorkerError::OutputTooLarge)?;
    let wire_len = entry_len
        .checked_add(1 + varint_len(entry_len))
        .ok_or(WorkerError::OutputTooLarge)?;
    buffered
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current
                .checked_add(wire_len)
                .filter(|&next| next <= MAX_INLINE_BYTES)
        })
        .map_err(|_| WorkerError::OutputTooLarge)?;
    Ok(())
}

fn rendered_output_len(path: &str, code: &str, map: Option<&SourceMapOutput>) -> Option<usize> {
    let Some(map) = map else {
        return Some(code.len());
    };
    let url_len = match map {
        SourceMapOutput::File(_) => Path::new(path).file_name()?.to_string_lossy().len() + 4,
        SourceMapOutput::Inline(url) => url.len(),
    };
    code.len()
        .checked_add((!code.ends_with('\n')) as usize + b"//# sourceMappingURL=".len())?
        .checked_add(url_len)
}

fn validate_worker_outputs(options: &Options, entries: &[Entry]) -> Result<(), Vec<String>> {
    if entries.len() > MAX_OUTPUTS {
        return Err(vec![
            "error: too many worker entries (limit 256)".to_string(),
        ]);
    }
    let mut paths = HashSet::new();
    for entry in entries {
        for (out, map) in [
            (&entry.js_out, options.source_maps),
            (&entry.dts_out, options.declaration_maps),
        ] {
            if let Some(path) = out {
                let normalized: PathBuf = Path::new(path).components().collect();
                if path.is_empty()
                    || path.contains('\\')
                    || path.contains('\0')
                    || Path::new(path).is_absolute()
                    || Path::new(path)
                        .components()
                        .any(|part| !matches!(part, Component::Normal(_)))
                    || normalized.to_str() != Some(path)
                {
                    return Err(vec![format!("error: invalid worker output path {path:?}")]);
                }
                for declared in [Some(path.clone()), map.then(|| format!("{path}.map"))]
                    .into_iter()
                    .flatten()
                {
                    if !paths.insert(declared.clone()) {
                        return Err(vec![format!("error: duplicate worker output {declared:?}")]);
                    }
                    if paths.len() > MAX_OUTPUTS {
                        return Err(vec![
                            "error: too many worker outputs (limit 256)".to_string(),
                        ]);
                    }
                }
            }
        }
    }
    Ok(())
}

fn validate_worker_inputs(
    inputs: &HashSet<String>,
    manifest: Option<&str>,
    entries: &[Entry],
    root: &Path,
) -> Result<bool, Vec<String>> {
    if !fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(vec![format!(
            "error: worker input root is not a directory {root:?}"
        )]);
    }
    let physical_root = fs::canonicalize(root).map_err(|e| {
        vec![format!(
            "error: cannot inspect worker input root {root:?}: {e}"
        )]
    })?;
    let mut linked_leaf = false;
    for path in manifest
        .into_iter()
        .chain(entries.iter().map(|entry| entry.src.as_str()))
    {
        if !inputs.contains(path) {
            return Err(vec![format!("error: undeclared worker input {path:?}")]);
        }
        if !normalized_input_path(path) {
            return Err(vec![format!("error: invalid worker input path {path:?}")]);
        }
        let mut current = root.to_path_buf();
        let full_path = root.join(path);
        let mut through_symlink = false;
        for part in Path::new(path).components() {
            current.push(part);
            let metadata = fs::symlink_metadata(&current)
                .map_err(|e| vec![format!("error: cannot inspect worker input {path:?}: {e}")])?;
            if current != full_path && metadata.file_type().is_symlink() {
                return Err(vec![format!(
                    "error: worker input has a symlinked parent {path:?}"
                )]);
            }
            through_symlink |= metadata.file_type().is_symlink();
            if through_symlink {
                let resolved = fs::canonicalize(&current).map_err(|e| {
                    vec![format!("error: cannot inspect worker input {path:?}: {e}")]
                })?;
                if !resolved.starts_with(&physical_root) {
                    return Err(vec![format!(
                        "error: worker input escapes private root {path:?}"
                    )]);
                }
            }
            if current == full_path {
                let regular = if metadata.file_type().is_symlink() {
                    fs::metadata(&current).is_ok_and(|target| target.is_file())
                } else {
                    metadata.is_file()
                };
                if !regular {
                    return Err(vec![format!(
                        "error: worker input is not a regular file {path:?}"
                    )]);
                }
                linked_leaf |= metadata.file_type().is_symlink();
            } else {
                let directory = if metadata.file_type().is_symlink() {
                    fs::metadata(&current).is_ok_and(|target| target.is_dir())
                } else {
                    metadata.is_dir()
                };
                if !directory {
                    return Err(vec![format!(
                        "error: worker input parent is not a directory {path:?}"
                    )]);
                }
            }
        }
    }
    Ok(linked_leaf)
}

// A file can grow after metadata preflight. Never hand an unbounded read to the parser.
fn read_bounded_input(path: &Path, limit: usize) -> io::Result<Option<Vec<u8>>> {
    read_bounded_file(fs::File::open(path)?, limit)
}

fn read_bounded_file(file: fs::File, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let mut content = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut content)?;
    Ok((content.len() <= limit).then_some(content))
}

fn open_worker_root(root: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)
}

fn check_worker_root(root: &Path, pinned: &fs::File) -> Result<(), Vec<String>> {
    let original = fs::symlink_metadata(root);
    let opened = pinned.metadata();
    if !matches!((original, opened), (Ok(path), Ok(fd))
        if path.is_dir() && path.dev() == fd.dev() && path.ino() == fd.ino())
    {
        return Err(vec![format!(
            "error: worker input root changed during request {root:?}"
        )]);
    }
    Ok(())
}

fn open_worker_source(root: &fs::File, path: &str) -> io::Result<fs::File> {
    if !normalized_input_path(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid source path",
        ));
    }
    let mut parent: Option<fs::File> = None;
    let mut components = Path::new(path).components().peekable();
    while let Some(Component::Normal(part)) = components.next() {
        let name = CString::new(part.as_bytes()).expect("normalized path has no NUL");
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | if components.peek().is_some() {
                libc::O_DIRECTORY
            } else {
                libc::O_NONBLOCK
            };
        let dir_fd = parent.as_ref().map_or(root.as_raw_fd(), AsRawFd::as_raw_fd);
        let fd = unsafe { libc::openat(dir_fd, name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { fs::File::from_raw_fd(fd) };
        if components.peek().is_none() {
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "source is not a regular file",
                ));
            }
            return Ok(file);
        }
        parent = Some(file);
    }
    unreachable!("normalized source path has at least one component")
}

fn open_worker_manifest(
    root: &Path,
    pinned: &fs::File,
    path: &str,
    linked: bool,
) -> io::Result<fs::File> {
    if !linked {
        return open_worker_source(pinned, path);
    }
    // Leaf symlinks receive a clone-private fallback, but their contents must still be
    // validated. Resolve their target only to obtain a relative name; open it via the
    // pinned root with nofollow on every component.
    let physical_root = fs::canonicalize(root)?;
    let target = fs::canonicalize(root.join(path))?;
    let relative = target.strip_prefix(physical_root).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "manifest escapes private root",
        )
    })?;
    open_worker_source(
        pinned,
        relative.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid manifest target path")
        })?,
    )
}

fn preflight_source_sizes(entries: &[Entry], root: &fs::File) -> Result<bool, Vec<String>> {
    let mut total = 0u64;
    let mut oversized = false;
    for entry in entries {
        let size = open_worker_source(root, &entry.src)
            .and_then(|file| file.metadata())
            .map_err(|e| {
                vec![format!(
                    "error: cannot inspect worker input {:?}: {e}",
                    entry.src
                )]
            })?
            .len();
        total = total.saturating_add(size);
        oversized |= size > MAX_SOURCE_BYTES as u64 || total > MAX_INPUT_BYTES as u64;
    }
    Ok(oversized)
}

fn worker_request_with_size(
    request: WorkRequest,
    input_root: &Path,
    frame_size: usize,
) -> Result<Vec<u8>, WorkerError> {
    // Bazel's multiline manifest paramfile is an argument to --manifest, not a flagfile
    // containing CLI options. Only unwrap that argument; parse all other flags as usual.
    let mut arguments = request.arguments;
    for i in 1..arguments.len() {
        if arguments[i - 1] == "--manifest" && arguments[i].starts_with('@') {
            if arguments[i].len() == 1 {
                return Err(WorkerError::Failure(vec![
                    "error: --manifest requires a file path".to_string(),
                ]));
            }
            arguments[i].remove(0);
        }
    }
    let Cli {
        options,
        cpus,
        manifest_path,
        positional,
    } = parse_args(arguments.into_iter())?;
    let input_dir = open_worker_root(input_root).map_err(|e| {
        vec![format!(
            "error: cannot open worker input root {input_root:?}: {e}"
        )]
    })?;
    check_worker_root(input_root, &input_dir)?;
    let result = (|| {
        let linked_manifest = if let Some(path) = manifest_path.as_deref() {
            validate_worker_inputs(&request.inputs, Some(path), &[], input_root)?
        } else {
            false
        };
        check_worker_root(input_root, &input_dir)?;
        let mut large_manifest = false;
        let manifest_content = if let Some(path) = manifest_path.as_deref() {
            let file = open_worker_manifest(input_root, &input_dir, path, linked_manifest)
                .map_err(|e| vec![format!("error: cannot read manifest {path}: {e}")])?;
            let size = file
                .metadata()
                .map_err(|e| vec![format!("error: cannot inspect manifest {path}: {e}")])?
                .len();
            if size > MAX_MANIFEST_BYTES as u64 {
                return Err(WorkerError::Failure(vec![format!(
                    "error: manifest {path} exceeds 4 MiB validation limit"
                )]));
            }
            let bytes = read_bounded_file(file, MAX_MANIFEST_BYTES)
                .map_err(|e| vec![format!("error: cannot read manifest {path}: {e}")])?
                .ok_or_else(|| {
                    WorkerError::Failure(vec![format!(
                        "error: manifest {path} exceeds 4 MiB validation limit"
                    )])
                })?;
            large_manifest = bytes.len() > MAX_WARM_MANIFEST_BYTES;
            Some(
                String::from_utf8(bytes)
                    .map_err(|e| vec![format!("error: cannot read manifest {path}: {e}")])?,
            )
        } else {
            None
        };
        check_worker_root(input_root, &input_dir)?;
        let entries = load_entries(
            &options,
            manifest_path,
            positional,
            Some(input_root),
            manifest_content,
        )?;
        let linked_source = validate_worker_inputs(&request.inputs, None, &entries, input_root)?;
        check_worker_root(input_root, &input_dir)?;
        validate_worker_outputs(&options, &entries)?;
        if let Some(entry) = entries.iter().find(|entry| is_declaration_file(&entry.src)) {
            return Err(WorkerError::Failure(vec![format!(
                "error: declaration file \"{}\" produces no outputs and cannot be a transpile entry",
                entry.src
            )]));
        }
        if linked_manifest || linked_source {
            return Err(WorkerError::UnsupportedConfig);
        }
        let large_sources = preflight_source_sizes(&entries, &input_dir)?;
        check_worker_root(input_root, &input_dir)?;
        if cpus > MAX_WORKER_CPUS
            || frame_size > MAX_WARM_REQUEST_BYTES
            || large_manifest
            || large_sources
        {
            return Err(WorkerError::UnsupportedConfig);
        }
        let transform_options = build_transform_options(&options);
        let next = AtomicUsize::new(0);
        let buffered = AtomicUsize::new(0);
        let too_large = AtomicBool::new(false);
        let source_grew = AtomicBool::new(false);
        let results: Vec<_> = thread::scope(|scope| {
            let threads: Vec<_> = (0..cpus.min(entries.len()))
                .map(|_| {
                    let next = &next;
                    let entries = &entries;
                    let options = &options;
                    let transform_options = &transform_options;
                    let input_root = input_root;
                    let input_dir = &input_dir;
                    let buffered = &buffered;
                    let too_large = &too_large;
                    let source_grew = &source_grew;
                    scope.spawn(move || {
                        let mut worker = Worker {
                            options,
                            transform_options,
                            input_root: Some(input_root),
                            allocator: Allocator::default(),
                        };
                        let mut results = Vec::new();
                        loop {
                            if too_large.load(Ordering::Relaxed)
                                || source_grew.load(Ordering::Relaxed)
                            {
                                return results;
                            }
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some(entry) = entries.get(i) else {
                                return results;
                            };
                            let result =
                                worker_inline_entry(&mut worker, entry, buffered, input_dir);
                            if matches!(result, Err(WorkerError::OutputTooLarge)) {
                                too_large.store(true, Ordering::Relaxed);
                                return results;
                            }
                            if matches!(result, Err(WorkerError::UnsupportedConfig)) {
                                source_grew.store(true, Ordering::Relaxed);
                                return results;
                            }
                            results.push((i, result));
                        }
                    })
                })
                .collect();
            threads
                .into_iter()
                .flat_map(|thread| thread.join().unwrap())
                .collect()
        });
        if source_grew.load(Ordering::Relaxed) {
            return Err(WorkerError::UnsupportedConfig);
        }
        if too_large.load(Ordering::Relaxed) {
            return Err(WorkerError::OutputTooLarge);
        }
        let mut results = results;
        results.sort_by_key(|(i, _)| *i);
        let mut inline = Vec::new();
        let mut errors = Vec::new();
        for (_, result) in results {
            match result {
                Ok(outputs) => {
                    for (path, bytes) in outputs {
                        add_inline_output(&mut inline, &path, &bytes)
                            .map_err(|_| WorkerError::OutputTooLarge)?;
                    }
                }
                Err(WorkerError::Failure(e)) => errors.extend(e),
                Err(other) => return Err(other),
            }
        }
        if errors.is_empty() {
            Ok(inline)
        } else {
            Err(WorkerError::Failure(errors))
        }
    })();
    check_worker_root(input_root, &input_dir)?;
    result
}

fn worker_inline_entry(
    worker: &mut Worker<'_>,
    entry: &Entry,
    buffered: &AtomicUsize,
    input_dir: &fs::File,
) -> Result<Vec<(String, Vec<u8>)>, WorkerError> {
    let bytes = read_bounded_file(
        open_worker_source(input_dir, &entry.src)
            .map_err(|e| vec![format!("error: cannot read {}: {e}", entry.src)])?,
        MAX_SOURCE_BYTES,
    )
    .map_err(|e| vec![format!("error: cannot read {}: {e}", entry.src)])?
    .ok_or(WorkerError::UnsupportedConfig)?;
    let content = String::from_utf8(bytes)
        .map_err(|e| vec![format!("error: cannot read {}: {e}", entry.src)])?;
    let outputs = worker.transpile_entry_with_content(entry, &content)?;
    let mut files = Vec::new();
    if let (Some(path), Some(code)) = (&entry.js_out, outputs.js_code) {
        let map = outputs.js_map.map(|map| {
            if worker.options.inline_source_maps {
                SourceMapOutput::Inline(map)
            } else {
                SourceMapOutput::File(map)
            }
        });
        reserve_inline_output(
            buffered,
            path,
            rendered_output_len(path, &code, map.as_ref()).ok_or(WorkerError::OutputTooLarge)?,
        )?;
        files.push((path.clone(), render_output(path, &code, map.as_ref())));
        if let Some(SourceMapOutput::File(map)) = map {
            reserve_inline_output(buffered, &format!("{path}.map"), map.len())?;
            files.push((format!("{path}.map"), map.into_bytes()));
        }
    }
    if let (Some(path), Some(code)) = (&entry.dts_out, outputs.dts_code) {
        let map = outputs.dts_map.map(SourceMapOutput::File);
        reserve_inline_output(
            buffered,
            path,
            rendered_output_len(path, &code, map.as_ref()).ok_or(WorkerError::OutputTooLarge)?,
        )?;
        files.push((path.clone(), render_output(path, &code, map.as_ref())));
        if let Some(SourceMapOutput::File(map)) = map {
            reserve_inline_output(buffered, &format!("{path}.map"), map.len())?;
            files.push((format!("{path}.map"), map.into_bytes()));
        }
    }
    Ok(files)
}

fn serve_worker(
    input: &mut impl Read,
    output: &mut impl Write,
    input_root: &Path,
) -> Result<(), String> {
    while let Some(frame) = read_frame(input)? {
        let request = parse_request(&frame)?;
        let request_id = request.request_id;
        let result = worker_request_with_size(request, input_root, frame.len());
        let fallback_reason = match &result {
            Err(WorkerError::UnsupportedConfig) => Some(1),
            Err(WorkerError::OutputTooLarge) => Some(2),
            _ => None,
        };
        let mut response = Vec::new();
        response.push(8); // WorkResponse.exit_code
        put_varint(
            if fallback_reason.is_some() {
                125
            } else if result.is_ok() {
                0
            } else {
                1
            },
            &mut response,
        );
        if let Err(WorkerError::Failure(errors)) = &result {
            put_bytes(2, bounded_failure_text(errors).as_bytes(), &mut response);
        }
        response.push(24); // WorkResponse.request_id
        put_varint(request_id as i64 as u64, &mut response);
        if let Some(reason) = fallback_reason {
            response.push(48); // WorkResponse.clone_private_fallback_reason
            put_varint(reason, &mut response); // UNSUPPORTED_CONFIG or OUTPUT_TOO_LARGE
        }
        if let Ok(inline) = result {
            put_bytes(5, &inline, &mut response);
        }
        let mut prefix = Vec::new();
        put_varint(response.len() as u64, &mut prefix);
        output.write_all(&prefix).map_err(|e| e.to_string())?;
        output.write_all(&response).map_err(|e| e.to_string())?;
        output.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn bounded_failure_text(errors: &[String]) -> String {
    // Leave room for the WorkResponse fields (including a negative request_id).
    const LIMIT: usize = MAX_INLINE_BYTES - 32;
    const TRUNCATED: &str = "... [truncated]\n";
    if errors.is_empty() {
        return "\n".to_string();
    }
    let mut text = String::new();
    for error in errors {
        let remaining = LIMIT - text.len();
        if error.len() + 1 <= remaining {
            text.push_str(error);
            text.push('\n');
        } else {
            if remaining < TRUNCATED.len() {
                let mut end = LIMIT - TRUNCATED.len();
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
            let available = remaining.saturating_sub(TRUNCATED.len());
            let mut end = available.min(error.len());
            while !error.is_char_boundary(end) {
                end -= 1;
            }
            text.push_str(&error[..end]);
            text.push_str(TRUNCATED);
            break;
        }
    }
    text
}

// Both paths are relative to the same root, or both are absolute.
fn path_relative_to(target: &Path, base_dir: &Path) -> PathBuf {
    let mut target_parts = target
        .components()
        .filter(|component| *component != Component::CurDir)
        .peekable();
    let mut base_parts = base_dir
        .components()
        .filter(|component| *component != Component::CurDir)
        .peekable();
    loop {
        match (target_parts.peek(), base_parts.peek()) {
            (Some(t), Some(b)) if t == b => {}
            _ => break,
        }
        target_parts.next();
        base_parts.next();
    }
    let mut relative: PathBuf = base_parts.map(|_| Component::ParentDir).collect();
    relative.extend(target_parts);
    relative
}

fn is_declaration_file(path: &str) -> bool {
    path.ends_with(".d.ts") || path.ends_with(".d.mts") || path.ends_with(".d.cts")
}

#[derive(Debug, Default)]
struct Outputs {
    js_code: Option<String>,
    js_map: Option<String>,
    dts_code: Option<String>,
    dts_map: Option<String>,
}

fn build_codegen_options(options: &Options, source_map_path: Option<PathBuf>) -> CodegenOptions {
    CodegenOptions {
        source_map_path,
        comments: if options.remove_comments {
            CommentOptions {
                normal: false,
                jsdoc: false,
                ..CommentOptions::default()
            }
        } else {
            CommentOptions::default()
        },
        ..Default::default()
    }
}

fn build_transform_options(options: &Options) -> TransformOptions {
    TransformOptions {
        assumptions: CompilerAssumptions {
            set_public_class_fields: !options.use_define_for_class_fields,
            ..Default::default()
        },
        typescript: {
            let mut typescript = TypeScriptOptions {
                remove_class_fields_without_initializer: !options.use_define_for_class_fields,
                only_remove_type_imports: options.only_remove_type_imports,
                // Like tsc's rewriteRelativeImportExtensions, but Babel semantics: any
                // slash-containing .ts/.tsx/.mts/.cts specifier is rewritten, and .tsx always
                // maps to .js (never .jsx).
                rewrite_import_extensions: options
                    .rewrite_extensions
                    .then_some(RewriteExtensionsMode::Rewrite),
                ..Default::default()
            };
            // The TypeScript transform must know the classic pragma so its import is not
            // stripped as type-only/unused.
            if let Some(pragma) = &options.jsx_pragma {
                typescript.jsx_pragma = pragma.clone().into();
            }
            if let Some(pragma_frag) = &options.jsx_pragma_frag {
                typescript.jsx_pragma_frag = pragma_frag.clone().into();
            }
            typescript
        },
        decorator: DecoratorOptions {
            legacy: options.experimental_decorators,
            emit_decorator_metadata: options.emit_decorator_metadata,
            strict_null_checks: !options.no_strict_null_checks,
        },
        jsx: JsxOptions {
            runtime: options.jsx,
            import_source: options.jsx_import_source.clone(),
            pragma: options.jsx_pragma.clone(),
            pragma_frag: options.jsx_pragma_frag.clone(),
            ..JsxOptions::default()
        },
        env: {
            let mut env = options.env.clone().unwrap_or_default();
            env.module = options.module;
            env
        },
        helper_loader: {
            let mut helper_loader = HelperLoaderOptions::default();
            if let Some(name) = &options.helpers_module {
                helper_loader.module_name = name.clone().into();
            }
            helper_loader
        },
        ..Default::default()
    }
}

// Finds module-level await (await expressions and `for await` outside any function), which is
// ESM-only syntax that oxc cannot rewrite for CommonJS.
struct TopLevelAwaitFinder {
    spans: Vec<Span>,
}

impl<'a> Visit<'a> for TopLevelAwaitFinder {
    fn visit_await_expression(&mut self, expr: &AwaitExpression<'a>) {
        self.spans.push(expr.span);
    }

    fn visit_for_of_statement(&mut self, stmt: &ForOfStatement<'a>) {
        if stmt.r#await {
            self.spans.push(stmt.span);
        } else {
            walk::walk_for_of_statement(self, stmt);
        }
    }

    fn visit_variable_declaration(&mut self, decl: &VariableDeclaration<'a>) {
        if decl.kind == VariableDeclarationKind::AwaitUsing {
            self.spans.push(decl.span);
        } else {
            walk::walk_variable_declaration(self, decl);
        }
    }

    fn visit_function(&mut self, _func: &Function<'a>, _flags: ScopeFlags) {}

    fn visit_arrow_function_expression(&mut self, _func: &ArrowFunctionExpression<'a>) {}
}

fn is_empty_export(stmt: &Statement) -> bool {
    matches!(stmt, Statement::ExportNamedDeclaration(decl) if decl.specifiers.is_empty())
}

// The transformer rewrites `export =`/`import x = require(...)` and erases type-only imports,
// but oxc has no ESM-to-CommonJS transform: any module syntax still present cannot be emitted
// as CommonJS. That includes `import.meta` (recorded in the module record) and top-level await
// (found by an AST walk).
fn commonjs_diagnostics(program: &Program, module_record: &ModuleRecord) -> Vec<OxcDiagnostic> {
    let mut await_finder = TopLevelAwaitFinder { spans: Vec::new() };
    await_finder.visit_program(program);
    program
        .body
        .iter()
        .filter(|stmt| stmt.is_module_declaration())
        .map(|stmt| {
            OxcDiagnostic::error(
                "ESM import/export syntax cannot be emitted as CommonJS: \
                 oxc only rewrites TypeScript `export =` and `import x = require(...)`",
            )
            .with_label(stmt.span())
        })
        .chain(module_record.import_metas.iter().map(|span| {
            OxcDiagnostic::error("import.meta cannot be emitted as CommonJS").with_label(*span)
        }))
        .chain(await_finder.spans.iter().map(|span| {
            OxcDiagnostic::error("top-level await cannot be emitted as CommonJS").with_label(*span)
        }))
        .collect()
}

fn check_diagnostics(
    filename: &str,
    source_text: &str,
    diagnostics: impl IntoIterator<Item = OxcDiagnostic>,
) -> Result<(), Vec<String>> {
    let mut diagnostics = diagnostics.into_iter().peekable();
    if diagnostics.peek().is_none() {
        return Ok(());
    }
    let handler = GraphicalReportHandler::new().with_theme(GraphicalTheme::none());
    // Arc-shared so each diagnostic does not clone the whole source text.
    let source = std::sync::Arc::new(NamedSource::new(filename, source_text.to_string()));
    Err(diagnostics
        .map(|diagnostic| {
            let diagnostic = diagnostic.with_source_code(source.clone());
            let mut s = String::new();
            handler.render_report(&mut s, diagnostic.as_ref()).unwrap();
            s
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(bytes: &[u8]) -> Vec<(u64, Vec<u8>)> {
        let mut offset = 0;
        let mut result = Vec::new();
        while offset < bytes.len() {
            let key = read_varint(bytes, &mut offset).unwrap();
            let value = if key & 7 == 2 {
                let size = read_varint(bytes, &mut offset).unwrap() as usize;
                let value = bytes[offset..offset + size].to_vec();
                offset += size;
                value
            } else {
                assert_eq!(key & 7, 0);
                let value = read_varint(bytes, &mut offset).unwrap();
                value.to_le_bytes().to_vec()
            };
            result.push((key >> 3, value));
        }
        result
    }

    fn request(id: i32, args: &[&str], inputs: &[&str]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for arg in args {
            put_bytes(1, arg.as_bytes(), &mut bytes);
        }
        for input in inputs {
            let mut entry = Vec::new();
            put_bytes(1, input.as_bytes(), &mut entry);
            put_bytes(2, b"digest", &mut entry);
            put_bytes(2, &entry, &mut bytes);
        }
        bytes.push(24);
        put_varint(id as i64 as u64, &mut bytes);
        bytes
    }

    fn worker_args(args: Vec<String>, inputs: &[&str]) -> Result<Vec<u8>, WorkerError> {
        worker_request_with_size(
            WorkRequest {
                arguments: args,
                inputs: inputs.iter().map(|input| input.to_string()).collect(),
                request_id: 0,
            },
            Path::new("."),
            0,
        )
    }

    fn worker_failure(args: Vec<String>, inputs: &[&str]) -> Vec<String> {
        match worker_args(args, inputs) {
            Err(WorkerError::Failure(errors)) => errors,
            other => panic!("expected nonfallback error, got {other:?}"),
        }
    }

    fn framed(bytes: &[u8]) -> Vec<u8> {
        let mut frame = Vec::new();
        put_varint(bytes.len() as u64, &mut frame);
        frame.extend_from_slice(bytes);
        frame
    }

    fn padded_request(id: i32, args: &[&str], inputs: &[&str]) -> Vec<u8> {
        let mut bytes = request(id, args, inputs);
        let mut padding = Vec::new();
        put_bytes(1, b"unused.ts", &mut padding);
        put_bytes(2, &vec![0; MAX_WARM_REQUEST_BYTES], &mut padding);
        put_bytes(2, &padding, &mut bytes);
        assert!(bytes.len() > MAX_WARM_REQUEST_BYTES);
        bytes
    }

    fn responses(mut bytes: &[u8]) -> Vec<Vec<(u64, Vec<u8>)>> {
        let mut result = Vec::new();
        while let Some(frame) = read_frame(&mut bytes).unwrap() {
            result.push(fields(&frame));
        }
        result
    }

    fn inline_files(response: &[(u64, Vec<u8>)]) -> Vec<(String, Vec<u8>)> {
        let inline = &response.iter().find(|(field, _)| *field == 5).unwrap().1;
        fields(inline)
            .into_iter()
            .map(|(field, entry)| {
                assert_eq!(field, 1);
                let entry = fields(&entry);
                assert_eq!(entry.len(), 2);
                assert_eq!((entry[0].0, entry[1].0), (1, 2));
                (
                    String::from_utf8(entry[0].1.clone()).unwrap(),
                    entry[1].1.clone(),
                )
            })
            .collect()
    }

    fn assert_fallback(reply: &[(u64, Vec<u8>)], request_id: u64, reason: u64) {
        assert_eq!(
            reply.iter().map(|(field, _)| *field).collect::<Vec<_>>(),
            [1, 3, 6]
        );
        assert_eq!(
            u64::from_le_bytes(reply[0].1.clone().try_into().unwrap()),
            125
        );
        assert_eq!(
            u64::from_le_bytes(reply[1].1.clone().try_into().unwrap()),
            request_id
        );
        assert_eq!(
            u64::from_le_bytes(reply[2].1.clone().try_into().unwrap()),
            reason
        );
    }

    fn assert_failure(reply: &[(u64, Vec<u8>)], request_id: u64) {
        assert_eq!(
            reply.iter().map(|(field, _)| *field).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(
            u64::from_le_bytes(reply[0].1.clone().try_into().unwrap()),
            1
        );
        assert_eq!(
            u64::from_le_bytes(reply[2].1.clone().try_into().unwrap()),
            request_id
        );
    }

    #[test]
    fn worker_startup_requires_fixed_relative_input_root() {
        let args = [
            "--private-input-root=../../inputs".to_string(),
            "--persistent_worker".to_string(),
        ];
        assert_eq!(
            worker_input_root(&args).unwrap(),
            Some(Path::new(PRIVATE_INPUT_ROOT))
        );
        for args in [
            vec!["--persistent_worker"],
            vec!["--private-input-root=/tmp/inputs", "--persistent_worker"],
            vec!["--private-input-root=../inputs", "--persistent_worker"],
            vec!["--persistent_worker", "--private-input-root=../../inputs"],
        ] {
            assert!(
                worker_input_root(&args.into_iter().map(str::to_string).collect::<Vec<_>>())
                    .is_err()
            );
        }
        assert!(
            worker_input_root(&["--emit-js".to_string()])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn worker_resolves_replaced_input_directory_for_each_frame() {
        let dir = worker_test_dir("worker_swap");
        fs::create_dir_all(dir.0.join("execroot/_main")).unwrap();
        fs::create_dir_all(dir.0.join("inputs/pkg")).unwrap();
        fs::write(
            dir.0.join("inputs/pkg/a.ts"),
            "export const first: number = 1;\n",
        )
        .unwrap();
        let first_out = dir.0.join("out/first.js");
        let second_out = dir.0.join("out/second.js");
        fs::write(
            dir.0.join("inputs/manifest.txt"),
            format!("pkg/a.ts\n{}\n", first_out.display()),
        )
        .unwrap();

        struct SwappingReader {
            first: io::Cursor<Vec<u8>>,
            second: io::Cursor<Vec<u8>>,
            dir: PathBuf,
            second_manifest: String,
            swapped: bool,
        }

        impl Read for SwappingReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let count = self.first.read(buf)?;
                if count != 0 {
                    return Ok(count);
                }
                if !self.swapped {
                    fs::rename(self.dir.join("inputs"), self.dir.join("previous-inputs"))?;
                    fs::create_dir_all(self.dir.join("inputs/pkg"))?;
                    fs::write(
                        self.dir.join("inputs/pkg/a.ts"),
                        "export const second: number = 2;\n",
                    )?;
                    fs::write(self.dir.join("inputs/manifest.txt"), &self.second_manifest)?;
                    self.swapped = true;
                }
                self.second.read(buf)
            }
        }

        let args = ["--emit-js", "--source-maps", "--manifest", "@manifest.txt"];
        let inputs = ["pkg/a.ts", "manifest.txt"];
        let mut input = SwappingReader {
            first: io::Cursor::new(framed(&request(1, &args, &inputs))),
            second: io::Cursor::new(framed(&request(2, &args, &inputs))),
            dir: dir.0.clone(),
            second_manifest: format!("pkg/a.ts\n{}\n", second_out.display()),
            swapped: false,
        };
        let root = dir.0.join("execroot/_main").join(PRIVATE_INPUT_ROOT);
        let mut output = Vec::new();
        serve_worker(&mut input, &mut output, &root).unwrap();
        assert!(input.swapped);
        let replies = responses(&output);
        assert_eq!(replies.len(), 2);
        for (index, reply) in replies.iter().enumerate() {
            let (expected, path) = if index == 0 {
                ("first = 1", &first_out)
            } else {
                ("second = 2", &second_out)
            };
            assert_eq!(
                u64::from_le_bytes(reply[0].1.clone().try_into().unwrap()),
                0
            );
            assert_eq!(
                u64::from_le_bytes(reply[1].1.clone().try_into().unwrap()),
                (index + 1) as u64
            );
            let files = inline_files(reply);
            assert_eq!(files.len(), 2);
            assert_eq!(&files[0].0, path.to_str().unwrap());
            assert!(String::from_utf8_lossy(&files[0].1).contains(expected));
            let map = String::from_utf8_lossy(&files[1].1);
            let logical_source = path_relative_to(Path::new("pkg/a.ts"), path.parent().unwrap());
            assert!(
                map.contains(&format!("\"sources\":[\"{}\"]", logical_source.display())),
                "{map}"
            );
            assert!(!map.contains("inputs/pkg/a.ts"), "{map}");
            assert!(!path.exists(), "worker published {path:?}");
            assert!(!path.with_extension("js.map").exists());
        }
    }

    #[test]
    fn worker_rejects_malformed_frames_and_request_fields() {
        let mut unknown = request(1, &["--emit-js"], &[]);
        unknown.extend_from_slice(&[56, 1]); // unsupported field 7
        let mut duplicate = request(1, &[], &[]);
        duplicate.extend_from_slice(&[24, 2]);
        let mut bad_input = Vec::new();
        put_bytes(1, b"a.ts", &mut bad_input);
        put_bytes(3, b"unknown", &mut bad_input);
        let mut bad_input_request = Vec::new();
        put_bytes(2, &bad_input, &mut bad_input_request);
        let duplicate_input = request(1, &[], &["a.ts", "a.ts"]);
        let mut duplicate_digest = Vec::new();
        put_bytes(1, b"a.ts", &mut duplicate_digest);
        put_bytes(2, b"a", &mut duplicate_digest);
        put_bytes(2, b"b", &mut duplicate_digest);
        let mut duplicate_digest_request = Vec::new();
        put_bytes(2, &duplicate_digest, &mut duplicate_digest_request);
        for bytes in [
            vec![0x80],
            vec![5, 10, 1],
            framed(&[10, 4, b'a']),
            framed(&[10, 1, 0xff]),
            framed(&[0]),
            framed(&unknown),
            framed(&duplicate),
            framed(&[24, 0x80]),
            framed(&[24, 0x80, 0x80, 0x80, 0x80, 0x10]),
            framed(&[10, 0x80]),
            framed(&[32, 1]),                            // nonzero cancel
            framed(&[40, 0x80]),                         // truncated verbosity
            framed(&[40, 0x80, 0x80, 0x80, 0x80, 0x10]), // verbosity outside int32
            framed(&[40, 0, 40, 1]),                     // duplicate verbosity
            framed(&[42, 0]),                            // wrong verbosity wire type
            framed(&[50, 0]),                            // sandbox_dir unsupported even when empty
            framed(&[18, 0]),                            // missing Input path
            framed(&bad_input_request),
            framed(&duplicate_input),
            framed(&duplicate_digest_request),
            framed(&request(1, &[], &["../escape.ts"])),
            framed(&request(1, &[], &["/absolute/a.ts"])),
        ] {
            let mut output = Vec::new();
            assert!(
                serve_worker(&mut bytes.as_slice(), &mut output, Path::new(".")).is_err(),
                "{bytes:?}"
            );
            assert!(output.is_empty());
        }
        assert!(read_frame(&mut [0x80, 0x80, 0x80, 0x01].as_slice()).is_err());
        let mut zero_controls = request(5, &["--emit-js"], &["pkg/a.ts"]);
        zero_controls.extend_from_slice(&[32, 0, 40, 0]);
        let parsed = parse_request(&zero_controls).unwrap();
        assert_eq!(parsed.request_id, 5);
        assert!(parsed.inputs.contains("pkg/a.ts"));
    }

    #[test]
    fn worker_retries_only_fully_validated_large_frames() {
        let dir = worker_test_dir("large_frame");
        let root = dir.0.join("private");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.ts"), "export const a = 1;\n").unwrap();
        fs::write(root.join("types.d.ts"), "export declare const a: number;\n").unwrap();
        let valid = padded_request(101, &["--emit-js", "a.ts", "out/a.js"], &["a.ts"]);
        let mut output = Vec::new();
        serve_worker(&mut framed(&valid).as_slice(), &mut output, &root).unwrap();
        assert_fallback(&responses(&output)[0], 101, 1);

        let mut malformed = valid;
        malformed.extend([24, 101]); // Duplicate request_id after an otherwise valid frame.
        let mut output = Vec::new();
        assert!(serve_worker(&mut framed(&malformed).as_slice(), &mut output, &root).is_err());
        assert!(output.is_empty());

        for (id, args, declared) in [
            (102, vec!["--emit-js", "a.ts", "../bad.js"], vec!["a.ts"]),
            (
                103,
                vec!["--emit-js", "missing.ts", "out/a.js"],
                vec!["a.ts"],
            ),
            (
                110,
                vec!["--emit-js", "types.d.ts", "out/a.js"],
                vec!["types.d.ts"],
            ),
        ] {
            let frame = padded_request(id, &args, &declared);
            let mut output = Vec::new();
            serve_worker(&mut framed(&frame).as_slice(), &mut output, &root).unwrap();
            assert_failure(&responses(&output)[0], id as u64);
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("../outside.ts", root.join("escape.ts")).unwrap();
            let frame =
                padded_request(104, &["--emit-js", "escape.ts", "out/a.js"], &["escape.ts"]);
            let mut output = Vec::new();
            serve_worker(&mut framed(&frame).as_slice(), &mut output, &root).unwrap();
            assert_failure(&responses(&output)[0], 104);
        }

        let mut prefix = Vec::new();
        put_varint(MAX_REQUEST_BYTES as u64 + 1, &mut prefix);
        assert!(read_frame(&mut prefix.as_slice()).is_err());
    }

    #[test]
    fn worker_preflights_source_and_manifest_bytes() {
        let dir = worker_test_dir("input_limits");
        let root = dir.0.join("private");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.ts"), "export const a = 1;\n").unwrap();
        let source = root.join("big.ts");
        fs::File::create(&source)
            .unwrap()
            .set_len(MAX_SOURCE_BYTES as u64 + 1)
            .unwrap();
        let mut input = framed(&request(
            105,
            &["--emit-js", "big.ts", "out/a.js"],
            &["big.ts"],
        ));

        let mut manifest = String::new();
        let part = "x".repeat(180);
        for i in 0..256 {
            manifest.push_str(&format!("a.ts\nout/{i}/{part}/{part}/{part}.js\n"));
        }
        assert!(manifest.len() > MAX_WARM_MANIFEST_BYTES);
        assert!(manifest.len() < MAX_MANIFEST_BYTES);
        fs::write(root.join("manifest.txt"), manifest).unwrap();
        input.extend(framed(&request(
            106,
            &["--emit-js", "a.ts", "out/a.js"],
            &["a.ts"],
        )));
        input.extend(framed(&request(
            107,
            &["--emit-js", "--manifest", "@manifest.txt"],
            &["manifest.txt", "a.ts"],
        )));

        let mut output = Vec::new();
        serve_worker(&mut input.as_slice(), &mut output, &root).unwrap();
        let replies = responses(&output);
        assert_fallback(&replies[0], 105, 1);
        assert_eq!(inline_files(&replies[1]).len(), 1);
        assert_fallback(&replies[2], 107, 1);

        fs::File::create(root.join("unvalidated.txt"))
            .unwrap()
            .set_len(MAX_MANIFEST_BYTES as u64 + 1)
            .unwrap();
        let frame = request(
            108,
            &["--emit-js", "--manifest", "@unvalidated.txt"],
            &["unvalidated.txt"],
        );
        let mut output = Vec::new();
        serve_worker(&mut framed(&frame).as_slice(), &mut output, &root).unwrap();
        assert_failure(&responses(&output)[0], 108);

        // A manifest past the warm threshold still cannot hide an undeclared source.
        let mut unsafe_manifest = fs::read_to_string(root.join("manifest.txt")).unwrap();
        unsafe_manifest.push_str("missing.ts\nout/unsafe.js\n");
        fs::write(root.join("unsafe.txt"), unsafe_manifest).unwrap();
        let frame = request(
            109,
            &["--emit-js", "--manifest", "@unsafe.txt"],
            &["unsafe.txt", "a.ts"],
        );
        let mut output = Vec::new();
        serve_worker(&mut framed(&frame).as_slice(), &mut output, &root).unwrap();
        assert_failure(&responses(&output)[0], 109);
    }

    #[test]
    fn bounded_reread_stops_growth_under_concurrent_workers() {
        let dir = worker_test_dir("input_growth");
        let source = dir.0.join("a.ts");
        fs::write(&source, "export const a = 1;\n").unwrap();
        let entries = [Entry {
            src: "a.ts".into(),
            js_out: Some("out/a.js".into()),
            dts_out: None,
        }];
        assert!(!preflight_source_sizes(&entries, &open_worker_root(&dir.0).unwrap()).unwrap());
        fs::OpenOptions::new()
            .write(true)
            .open(&source)
            .unwrap()
            .set_len(MAX_SOURCE_BYTES as u64 + 1)
            .unwrap();
        thread::scope(|scope| {
            for _ in 0..16 {
                let source = &source;
                scope.spawn(move || {
                    assert!(
                        read_bounded_input(source, MAX_SOURCE_BYTES)
                            .unwrap()
                            .is_none()
                    );
                });
            }
        });
        let options = js_options();
        let transforms = build_transform_options(&options);
        let mut worker = Worker {
            options: &options,
            transform_options: &transforms,
            input_root: Some(&dir.0),
            allocator: Allocator::default(),
        };
        assert_eq!(
            worker_inline_entry(
                &mut worker,
                &entries[0],
                &AtomicUsize::new(0),
                &open_worker_root(&dir.0).unwrap(),
            ),
            Err(WorkerError::UnsupportedConfig)
        );

        let many = (0..5)
            .map(|i| {
                let src = format!("aggregate-{i}.ts");
                fs::File::create(dir.0.join(&src))
                    .unwrap()
                    .set_len(900_000)
                    .unwrap();
                Entry {
                    src,
                    js_out: None,
                    dts_out: None,
                }
            })
            .collect::<Vec<_>>();
        assert!(many.iter().all(|entry| {
            fs::metadata(dir.0.join(&entry.src)).unwrap().len() < MAX_SOURCE_BYTES as u64
        }));
        assert!(preflight_source_sizes(&many, &open_worker_root(&dir.0).unwrap()).unwrap());
    }

    #[test]
    fn worker_responds_to_verbose_requests() {
        let dir = worker_test_dir("worker_verbosity");
        let src = write_file(&dir.0, "a.ts", "export const x: number = 1;\n");
        let src = src.to_str().unwrap();
        let mut input = Vec::new();
        for (id, verbosity) in [(71, 10), (72, -1)] {
            let mut work = request(id, &["--emit-js", src, "verbose/a.js"], &[src]);
            work.push(40); // WorkRequest.verbosity
            put_varint(verbosity as i64 as u64, &mut work);
            input.extend(framed(&work));
        }
        let mut output = Vec::new();
        serve_worker(&mut input.as_slice(), &mut output, Path::new(".")).unwrap();
        let replies = responses(&output);
        assert_eq!(replies.len(), 2);
        for (reply, id) in replies.iter().zip([71, 72]) {
            assert_eq!(
                u64::from_le_bytes(reply[0].1.clone().try_into().unwrap()),
                0
            );
            assert_eq!(
                u64::from_le_bytes(reply[1].1.clone().try_into().unwrap()),
                id
            );
            let files = inline_files(reply);
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].0, "verbose/a.js");
            assert!(String::from_utf8_lossy(&files[0].1).contains("export const x = 1"));
        }
    }

    #[test]
    fn worker_requests_contained_retry_for_large_source() {
        let dir = worker_test_dir("worker_large_output");
        let source = format!(
            "export const blob: string = \"{}\";\n",
            "a".repeat(MAX_INLINE_BYTES)
        );
        let src = write_file(&dir.0, "a.ts", &source);
        let src = src.to_str().unwrap();
        let input = framed(&request(73, &["--emit-js", src, "large/a.js"], &[src]));
        let mut output = Vec::new();
        serve_worker(&mut input.as_slice(), &mut output, Path::new(".")).unwrap();
        let replies = responses(&output);
        assert_eq!(replies.len(), 1);
        let reply = &replies[0];
        assert_fallback(reply, 73, 1);
        assert!(!Path::new("large/a.js").exists());
    }

    #[test]
    #[cfg(unix)]
    fn worker_only_retries_contained_declared_symlinks_and_valid_high_cpu_requests() {
        use std::os::unix::fs::symlink;

        let dir = worker_test_dir("unsupported_config");
        let root = dir.0.join("private");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.ts"), "export const value: number = 1;\n").unwrap();
        symlink("a.ts", root.join("alias.ts")).unwrap();
        fs::write(root.join("manifest.txt"), "a.ts\nresults/a.js\n").unwrap();
        symlink("manifest.txt", root.join("alias-manifest.txt")).unwrap();

        let cases: &[(i32, &[&str], &[&str])] = &[
            (
                81,
                &["--emit-js", "alias.ts", "results/a.js"],
                &["alias.ts"],
            ),
            (
                82,
                &["--emit-js", "--manifest", "@alias-manifest.txt"],
                &["alias-manifest.txt", "a.ts"],
            ),
            (
                83,
                &["--emit-js", "--cpus", "17", "a.ts", "results/a.js"],
                &["a.ts"],
            ),
        ];
        let mut input = Vec::new();
        for (id, args, declared) in cases {
            input.extend(framed(&request(*id, args, declared)));
        }
        let mut output = Vec::new();
        serve_worker(&mut input.as_slice(), &mut output, &root).unwrap();
        let replies = responses(&output);
        assert_eq!(replies.len(), cases.len());
        for (reply, (id, _, _)) in replies.iter().zip(cases) {
            assert_fallback(reply, *id as u64, 1);
        }
    }

    #[test]
    #[cfg(unix)]
    fn worker_does_not_retry_undeclared_traversing_or_escaping_inputs() {
        use std::os::unix::fs::symlink;

        let dir = worker_test_dir("unsafe_fallback");
        let root = dir.0.join("private");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.ts"), "export const value: number = 1;\n").unwrap();
        fs::write(dir.0.join("outside.ts"), "export const outside = 1;\n").unwrap();
        fs::write(dir.0.join("outside-manifest.txt"), "a.ts\nresults/a.js\n").unwrap();
        symlink("../outside.ts", root.join("escape.ts")).unwrap();
        symlink("../outside-manifest.txt", root.join("escape-manifest.txt")).unwrap();
        symlink("..", root.join("outside-dir")).unwrap();
        symlink("missing.ts", root.join("dangling.ts")).unwrap();
        fs::create_dir(root.join("actual-dir")).unwrap();
        fs::write(root.join("actual-dir/a.ts"), "export const hidden = 1;\n").unwrap();
        symlink("actual-dir", root.join("alias-dir")).unwrap();
        fs::write(
            root.join("bad-manifest.txt"),
            "../outside.ts\nresults/a.js\n",
        )
        .unwrap();

        let cases: &[(i32, &[&str], &[&str])] = &[
            (84, &["--emit-js", "a.ts", "results/a.js"], &[]),
            (
                86,
                &["--emit-js", "escape.ts", "results/a.js"],
                &["escape.ts"],
            ),
            (
                87,
                &["--emit-js", "outside-dir/outside.ts", "results/a.js"],
                &["outside-dir/outside.ts"],
            ),
            (
                88,
                &["--emit-js", "dangling.ts", "results/a.js"],
                &["dangling.ts"],
            ),
            (
                89,
                &["--emit-js", "--cpus", "17", "a.ts", "../bad.js"],
                &["a.ts"],
            ),
            (
                90,
                &["--emit-js", "--manifest", "@bad-manifest.txt"],
                &["bad-manifest.txt"],
            ),
            (
                91,
                &["--emit-js", "--manifest", "@escape-manifest.txt"],
                &["escape-manifest.txt", "a.ts"],
            ),
            (
                92,
                &["--emit-js", "alias-dir/a.ts", "results/a.js"],
                &["alias-dir/a.ts"],
            ),
        ];
        let mut input = Vec::new();
        for (id, args, declared) in cases {
            input.extend(framed(&request(*id, args, declared)));
        }
        let mut output = Vec::new();
        serve_worker(&mut input.as_slice(), &mut output, &root).unwrap();
        for (reply, (id, _, _)) in responses(&output).iter().zip(cases) {
            assert_failure(reply, *id as u64);
        }
        assert_eq!(responses(&output).len(), cases.len());

        let traversal = request(
            85,
            &["--emit-js", "../outside.ts", "results/a.js"],
            &["../outside.ts"],
        );
        let mut output = Vec::new();
        assert!(serve_worker(&mut framed(&traversal).as_slice(), &mut output, &root).is_err());
        assert!(output.is_empty());

        let mut malformed = request(94, &["--emit-js", "a.ts", "results/a.js"], &["a.ts"]);
        malformed.extend([24, 95]); // duplicate request_id is a protocol failure, not a retry.
        let mut output = Vec::new();
        assert!(serve_worker(&mut framed(&malformed).as_slice(), &mut output, &root).is_err());
        assert!(output.is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn worker_source_cannot_escape_after_validation() {
        use std::os::unix::fs::symlink;

        let dir = worker_test_dir("source_swap");
        let root = dir.0.join("private");
        fs::create_dir(&root).unwrap();
        fs::create_dir(dir.0.join("outside")).unwrap();
        fs::write(root.join("a.ts"), "export const inside = 1;\n").unwrap();
        fs::create_dir(root.join("pkg")).unwrap();
        fs::write(root.join("pkg/b.ts"), "export const inside = 2;\n").unwrap();
        fs::write(dir.0.join("outside/a.ts"), "export const secret = 1;\n").unwrap();
        fs::write(dir.0.join("outside/b.ts"), "export const secret = 2;\n").unwrap();
        let entries = [
            Entry {
                src: "a.ts".into(),
                js_out: Some("out/a.js".into()),
                dts_out: None,
            },
            Entry {
                src: "pkg/b.ts".into(),
                js_out: Some("out/b.js".into()),
                dts_out: None,
            },
        ];
        let inputs = HashSet::from(["a.ts".to_string(), "pkg/b.ts".to_string()]);
        assert!(!validate_worker_inputs(&inputs, None, &entries, &root).unwrap());
        let input_dir = open_worker_root(&root).unwrap();

        fs::rename(root.join("a.ts"), root.join("old-a.ts")).unwrap();
        symlink("../outside/a.ts", root.join("a.ts")).unwrap();
        fs::rename(root.join("pkg"), root.join("old-pkg")).unwrap();
        symlink("../outside", root.join("pkg")).unwrap();

        let options = js_options();
        let transforms = build_transform_options(&options);
        let mut worker = Worker {
            options: &options,
            transform_options: &transforms,
            input_root: Some(&root),
            allocator: Allocator::default(),
        };
        for entry in &entries {
            assert!(matches!(
                worker_inline_entry(&mut worker, entry, &AtomicUsize::new(0), &input_dir),
                Err(WorkerError::Failure(_))
            ));
        }
    }

    #[test]
    fn worker_manifest_swap_after_validation_cannot_escape_pinned_root() {
        use std::os::unix::fs::symlink;

        let dir = worker_test_dir("manifest_swap");
        let root = dir.0.join("private");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("manifest.txt"), "a.ts\nout/a.js\n").unwrap();
        fs::write(dir.0.join("outside.txt"), "secret.ts\nout/secret.js\n").unwrap();
        let pinned = open_worker_root(&root).unwrap();
        let inputs = HashSet::from(["manifest.txt".to_string()]);
        assert!(!validate_worker_inputs(&inputs, Some("manifest.txt"), &[], &root).unwrap());

        fs::rename(root.join("manifest.txt"), root.join("original.txt")).unwrap();
        symlink("../outside.txt", root.join("manifest.txt")).unwrap();
        assert!(open_worker_manifest(&root, &pinned, "manifest.txt", false).is_err());

        // A manifest that was already a contained symlink still gets validated for
        // fallback, but its target must be opened from the pinned root.
        fs::write(root.join("target.txt"), "a.ts\nout/a.js\n").unwrap();
        fs::remove_file(root.join("manifest.txt")).unwrap();
        symlink("target.txt", root.join("manifest.txt")).unwrap();
        assert!(validate_worker_inputs(&inputs, Some("manifest.txt"), &[], &root).unwrap());
        fs::remove_file(root.join("manifest.txt")).unwrap();
        symlink("../outside.txt", root.join("manifest.txt")).unwrap();
        assert!(open_worker_manifest(&root, &pinned, "manifest.txt", true).is_err());
    }

    #[test]
    fn worker_rejects_root_replacement_during_request() {
        let dir = worker_test_dir("root_replacement");
        let root = dir.0.join("private");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.ts"), "export const original = 1;\n").unwrap();
        let pinned = open_worker_root(&root).unwrap();
        let entries = [Entry {
            src: "a.ts".into(),
            js_out: Some("out/a.js".into()),
            dts_out: None,
        }];
        let inputs = HashSet::from(["a.ts".to_string()]);
        check_worker_root(&root, &pinned).unwrap();
        assert!(!validate_worker_inputs(&inputs, None, &entries, &root).unwrap());

        fs::rename(&root, dir.0.join("original-private")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.ts"), "export const replacement = 1;\n").unwrap();
        assert!(!preflight_source_sizes(&entries, &pinned).unwrap());
        let mut contents = String::new();
        open_worker_source(&pinned, "a.ts")
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "export const original = 1;\n");
        assert!(check_worker_root(&root, &pinned).unwrap_err()[0].contains("changed"));
    }

    #[test]
    fn worker_bounds_failure_frame_for_enormous_unknown_flag() {
        let dir = worker_test_dir("failure_frame_budget");
        let flag = format!("--{}", "\u{e9}".repeat(MAX_INLINE_BYTES));
        let frame = request(-1, &["--emit-js", &flag], &[]);
        let mut output = Vec::new();
        serve_worker(&mut framed(&frame).as_slice(), &mut output, &dir.0).unwrap();
        let mut bytes = output.as_slice();
        let reply = read_frame(&mut bytes).unwrap().unwrap();
        assert!(reply.len() <= MAX_INLINE_BYTES);
        let fields = fields(&reply);
        assert_failure(&fields, u64::MAX);
        let text = std::str::from_utf8(&fields[1].1).unwrap();
        assert!(text.starts_with("error: unknown flag"));
        assert!(text.ends_with("... [truncated]\n"));
        assert!(bytes.is_empty());

        let nearly_full = "x".repeat(MAX_INLINE_BYTES - 34);
        let text = bounded_failure_text(&[nearly_full, "second error".into()]);
        assert!(text.len() <= MAX_INLINE_BYTES - 32);
        assert!(text.ends_with("... [truncated]\n"));
        assert_eq!(
            bounded_failure_text(&["short error".into()]),
            "short error\n"
        );
    }

    #[test]
    fn inline_budget_is_shared_across_threads_and_checked_before_rendering() {
        for map in [
            None,
            Some(SourceMapOutput::File("{}".into())),
            Some(SourceMapOutput::Inline(
                "data:application/json;base64,e30=".into(),
            )),
        ] {
            for code in ["export {};", "export {};\n"] {
                assert_eq!(
                    rendered_output_len("out/a.js", code, map.as_ref()),
                    Some(render_output("out/a.js", code, map.as_ref()).len())
                );
            }
        }
        let buffered = AtomicUsize::new(0);
        thread::scope(|scope| {
            for _ in 0..16 {
                scope.spawn(
                    || {
                        while reserve_inline_output(&buffered, "out/a.js", 7000).is_ok() {}
                    },
                );
            }
        });
        assert!(buffered.load(Ordering::Relaxed) <= MAX_INLINE_BYTES);
        assert_eq!(
            reserve_inline_output(&buffered, "out/oversized.js", MAX_INLINE_BYTES),
            Err(WorkerError::OutputTooLarge)
        );
        let dir = worker_test_dir("bounded_render");
        let source = format!("export const blob = \"{}\";\n", "a".repeat(700_000));
        fs::write(dir.0.join("a.ts"), source).unwrap();
        let options = js_options();
        let transforms = build_transform_options(&options);
        let mut worker = Worker {
            options: &options,
            transform_options: &transforms,
            input_root: Some(&dir.0),
            allocator: Allocator::default(),
        };
        let buffered = AtomicUsize::new(MAX_INLINE_BYTES - 10);
        let entry = Entry {
            src: "a.ts".into(),
            js_out: Some("out/a.js".into()),
            dts_out: None,
        };
        assert_eq!(
            worker_inline_entry(
                &mut worker,
                &entry,
                &buffered,
                &open_worker_root(&dir.0).unwrap()
            ),
            Err(WorkerError::OutputTooLarge)
        );
        assert_eq!(buffered.load(Ordering::Relaxed), MAX_INLINE_BYTES - 10);
    }

    #[test]
    fn worker_retries_when_aggregate_output_exceeds_budget() {
        let dir = worker_test_dir("aggregate_budget");
        let source = format!("export const blob = \"{}\";\n", "a".repeat(550_000));
        let first = write_file(&dir.0, "first.ts", &source);
        let second = write_file(&dir.0, "second.ts", &source);
        let first = first.to_str().unwrap();
        let second = second.to_str().unwrap();
        let mut input = framed(&request(
            92,
            &["--emit-js", first, "aggregate/first.js"],
            &[first],
        ));
        input.extend(framed(&request(
            93,
            &[
                "--emit-js",
                "--cpus",
                "2",
                first,
                "aggregate/first.js",
                second,
                "aggregate/second.js",
            ],
            &[first, second],
        )));
        let mut output = Vec::new();
        serve_worker(&mut input.as_slice(), &mut output, Path::new(".")).unwrap();
        let replies = responses(&output);
        assert_eq!(replies.len(), 2);
        assert_eq!(
            u64::from_le_bytes(replies[0][0].1.clone().try_into().unwrap()),
            0
        );
        assert_eq!(inline_files(&replies[0]).len(), 1);
        assert_fallback(&replies[1], 93, 2);
    }

    #[test]
    fn worker_isolates_requests_and_rejects_unsafe_outputs() {
        let dir = worker_test_dir("worker_isolation");
        let src = write_file(&dir.0, "a.ts", "export const x: number = 1;\n");
        let src = src.to_str().unwrap();
        let out = "worker-inline-unique/a.js";
        let mut input = Vec::new();
        for (id, args) in [
            (7, vec!["--emit-js", src, out]),
            (8, vec!["--emit-dts", src, "../escape.d.ts"]),
            (9, vec!["--emit-dts", src, "worker-inline-unique/a.d.ts"]),
        ] {
            input.extend(framed(&request(id, &args, &[src])));
        }
        let mut output = Vec::new();
        serve_worker(&mut input.as_slice(), &mut output, Path::new(".")).unwrap();
        let responses = responses(&output);
        assert_eq!(responses.len(), 3);
        for (response, id, code) in [
            (&responses[0], 7, 0),
            (&responses[1], 8, 1),
            (&responses[2], 9, 0),
        ] {
            assert_eq!(
                u64::from_le_bytes(response[0].1.clone().try_into().unwrap()),
                code
            );
            assert_eq!(
                u64::from_le_bytes(
                    response
                        .iter()
                        .find(|(f, _)| *f == 3)
                        .unwrap()
                        .1
                        .clone()
                        .try_into()
                        .unwrap()
                ),
                id
            );
        }
        assert!(String::from_utf8_lossy(&responses[1][1].1).contains("invalid worker output path"));
        assert!(
            String::from_utf8_lossy(&inline_files(&responses[0])[0].1)
                .contains("export const x = 1")
        );
        assert!(
            String::from_utf8_lossy(&inline_files(&responses[2])[0].1)
                .contains("declare const x: number")
        );
        assert!(!Path::new(out).exists());

        for paths in [
            vec![src, "a//b.js"],
            vec![src, "a/./b.js"],
            vec![src, "a\\b.js"],
            vec![src, "a.js", src, "a.js"],
        ] {
            assert!(
                worker_args(
                    std::iter::once("--emit-js".to_string())
                        .chain(paths.into_iter().map(str::to_string))
                        .collect(),
                    &[src],
                )
                .is_err()
            );
        }
        assert_eq!(
            worker_args(
                vec!["--emit-js", "--cpus", "17", src, out]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
                &[src],
            ),
            Err(WorkerError::UnsupportedConfig)
        );
    }

    #[test]
    fn worker_matches_one_shot_bytes_with_manifest_and_maps() {
        let dir = worker_test_dir("worker_parity");
        let mut worker_manifest = String::new();
        let mut disk_manifest = String::new();
        let mut sources = Vec::new();
        for i in 0..4 {
            let src = write_file(
                &dir.0,
                &format!("{i}.ts"),
                &format!("export const x{i}: number = {i};\n"),
            );
            worker_manifest.push_str(&format!(
                "{}\nworker-parity/{i}.js\nworker-parity/{i}.d.ts\n",
                src.display()
            ));
            disk_manifest.push_str(&format!(
                "{}\n{}\n{}\n",
                src.display(),
                dir.0.join(format!("out/{i}.js")).display(),
                dir.0.join(format!("out/{i}.d.ts")).display()
            ));
            sources.push(src);
        }
        let manifest = write_file(&dir.0, "manifest.txt", &worker_manifest);
        let disk_manifest = write_file(&dir.0, "disk-manifest.txt", &disk_manifest);
        let flags = [
            "--emit-js",
            "--emit-dts",
            "--source-maps",
            "--declaration-maps",
            "--source-root",
            "/src",
            "--source-root-dir",
            dir.0.to_str().unwrap(),
            "--cpus",
            "4",
            "--manifest",
        ];
        let mut one_shot = flags.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        one_shot.push(disk_manifest.to_str().unwrap().to_string());
        run(one_shot.into_iter()).unwrap();

        let mut request_args = flags.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        request_args.push(format!("@{}", manifest.display()));
        let inputs = sources
            .iter()
            .map(|src| src.to_str().unwrap())
            .chain(std::iter::once(manifest.to_str().unwrap()))
            .collect::<Vec<_>>();
        let arguments = request_args.iter().map(String::as_str).collect::<Vec<_>>();
        let wire_request = framed(&request(42, &arguments, &inputs));
        let mut response = Vec::new();
        serve_worker(&mut wire_request.as_slice(), &mut response, Path::new(".")).unwrap();
        let responses = responses(&response);
        assert_eq!(responses.len(), 1);
        assert_eq!(
            u64::from_le_bytes(responses[0][0].1.clone().try_into().unwrap()),
            0
        );
        assert_eq!(
            u64::from_le_bytes(responses[0][1].1.clone().try_into().unwrap()),
            42
        );
        let files = inline_files(&responses[0]);
        assert_eq!(files.len(), 16);
        for (index, (path, bytes)) in files.into_iter().enumerate() {
            assert!(
                path.starts_with(&format!("worker-parity/{}.", index / 4)),
                "{path}"
            );
            let disk = dir
                .0
                .join("out")
                .join(path.strip_prefix("worker-parity/").unwrap());
            assert_eq!(bytes, fs::read(disk).unwrap(), "{path}");
            assert!(!Path::new(&path).exists(), "worker wrote {path}");
        }
    }

    #[test]
    fn worker_accepts_dash_prefixed_source_after_argument_separator() {
        let dir = worker_test_dir("dash_source");
        fs::write(
            dir.0.join("--example.ts"),
            "export const value: number = 7;\n",
        )
        .unwrap();
        let arguments = ["--emit-js", "--", "--example.ts", "out/example.js"];
        let mut output = Vec::new();
        serve_worker(
            &mut framed(&request(1, &arguments, &["--example.ts"])).as_slice(),
            &mut output,
            &dir.0,
        )
        .unwrap();
        let replies = responses(&output);
        let files = inline_files(&replies[0]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "out/example.js");
        assert!(String::from_utf8_lossy(&files[0].1).contains("value = 7"));
    }

    #[test]
    fn worker_requires_declared_regular_manifest_and_source_inputs() {
        let dir = worker_test_dir("worker_inputs");
        let src = write_file(&dir.0, "a.ts", "export const x: number = 1;\n");
        let manifest = write_file(
            &dir.0,
            "manifest.txt",
            &format!("{}\nworker-inputs/a.js\n", src.display()),
        );
        let args = vec![
            "--emit-js".to_string(),
            "--manifest".to_string(),
            format!("@{}", manifest.display()),
        ];
        let manifest_path = manifest.to_str().unwrap();
        let src_path = src.to_str().unwrap();
        let missing_manifest = worker_failure(args.clone(), &[src_path]);
        assert!(
            missing_manifest[0].contains("undeclared worker input"),
            "{missing_manifest:?}"
        );
        let missing_source = worker_failure(args.clone(), &[manifest_path]);
        assert!(
            missing_source[0].contains("undeclared worker input"),
            "{missing_source:?}"
        );
        let result = worker_args(args, &[manifest_path, src_path]).unwrap();
        assert_eq!(fields(&result).len(), 1);

        let directory_input = worker_failure(
            vec!["--emit-js", dir.0.to_str().unwrap(), "worker-inputs/a.js"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            &[dir.0.to_str().unwrap()],
        );
        assert!(
            directory_input[0].contains("not a regular file"),
            "{directory_input:?}"
        );

        let absolute = fs::canonicalize(&src).unwrap();
        let absolute = absolute.to_str().unwrap();
        let error = worker_failure(
            vec!["--emit-js", absolute, "worker-inputs/a.js"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            &[absolute],
        );
        assert!(error[0].contains("invalid worker input path"), "{error:?}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let linked_file = dir.0.join("alias.ts");
            symlink("a.ts", &linked_file).unwrap();
            let linked_file = linked_file.to_str().unwrap();
            let args = vec!["--emit-js", linked_file, "worker-inputs/a.js"]
                .into_iter()
                .map(str::to_string)
                .collect();
            assert_eq!(
                worker_args(args, &[linked_file]),
                Err(WorkerError::UnsupportedConfig)
            );

            symlink(".", dir.0.join("linked")).unwrap();
            let linked_parent = dir.0.join("linked/a.ts");
            let linked_parent = linked_parent.to_str().unwrap();
            let args = vec!["--emit-js", linked_parent, "worker-inputs/a.js"]
                .into_iter()
                .map(str::to_string)
                .collect();
            let error = worker_failure(args, &[linked_parent]);
            assert!(error[0].contains("symlinked parent"), "{error:?}");

            symlink("manifest.txt", dir.0.join("alias-manifest.txt")).unwrap();
            let linked_manifest = dir.0.join("alias-manifest.txt");
            let linked_manifest = linked_manifest.to_str().unwrap();
            let args = vec![
                "--emit-js".to_string(),
                "--manifest".to_string(),
                format!("@{linked_manifest}"),
            ];
            assert_eq!(
                worker_args(args, &[linked_manifest, src_path]),
                Err(WorkerError::UnsupportedConfig)
            );
        }
    }

    #[test]
    fn worker_bounds_inline_message_and_output_count() {
        let mut inline = Vec::new();
        assert!(add_inline_output(&mut inline, "a.js", &vec![0; MAX_INLINE_BYTES]).is_err());
        assert!(inline.is_empty());
        let entries: Vec<_> = (0..257)
            .map(|i| Entry {
                src: "a.ts".into(),
                js_out: Some(format!("{i}.js")),
                dts_out: None,
            })
            .collect();
        assert!(validate_worker_outputs(&js_options(), &entries).is_err());
        let entries = vec![Entry {
            src: "a.ts".into(),
            js_out: Some("a.js".into()),
            dts_out: Some("a.js.map".into()),
        }];
        let options = Options {
            source_maps: true,
            ..default_options()
        };
        assert!(validate_worker_outputs(&options, &entries).is_err());
    }

    struct WorkerTestDir(PathBuf);

    impl Drop for WorkerTestDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn worker_test_dir(name: &str) -> WorkerTestDir {
        let path = PathBuf::from(format!("worker_fixture_{name}_{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        fs::create_dir(path.join("out")).unwrap();
        WorkerTestDir(path)
    }

    fn test_dir(name: &str) -> PathBuf {
        let base = std::env::var_os("TEST_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(name);
        fs::create_dir_all(dir.join("out")).unwrap();
        dir
    }

    fn args<'a>(list: &'a [&'a str]) -> impl Iterator<Item = String> + 'a {
        list.iter().map(|s| s.to_string())
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn write_file(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, content).unwrap();
        path
    }

    fn run_in(
        dir: &Path,
        flags: &[&str],
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> Result<(), Vec<String>> {
        let mut cli: Vec<String> = flags.iter().map(|s| s.to_string()).collect();
        cli.extend(
            paths
                .into_iter()
                .map(|p| dir.join(p).to_str().unwrap().to_string()),
        );
        run(cli.into_iter())
    }

    fn transpile(
        filename: &str,
        source_text: &str,
        options: &Options,
    ) -> Result<Outputs, Vec<String>> {
        Worker {
            options,
            transform_options: &build_transform_options(options),
            input_root: None,
            allocator: Allocator::default(),
        }
        .transpile_source(
            filename,
            source_text,
            options.emit_js,
            options.emit_dts,
            Path::new(filename),
            Path::new(filename),
        )
    }

    fn default_options() -> Options {
        Options {
            emit_js: true,
            emit_dts: true,
            ..Options::default()
        }
    }

    fn js_options() -> Options {
        Options {
            emit_dts: false,
            ..default_options()
        }
    }

    fn target_options(target: &str) -> Options {
        Options {
            env: Some(EnvOptions::from_target(target).unwrap()),
            ..js_options()
        }
    }

    fn commonjs_options() -> Options {
        Options {
            module: Module::CommonJS,
            ..js_options()
        }
    }

    fn esm_options() -> Options {
        Options {
            module: Module::Esm,
            ..js_options()
        }
    }

    fn transpile_js(filename: &str, source_text: &str, options: &Options) -> String {
        transpile(filename, source_text, options)
            .unwrap()
            .js_code
            .unwrap()
    }

    fn transpile_err(filename: &str, source_text: &str, options: &Options) -> String {
        transpile(filename, source_text, options)
            .unwrap_err()
            .concat()
    }

    fn transpile_single_err(filename: &str, source_text: &str, options: &Options) -> String {
        let errors = transpile(filename, source_text, options).unwrap_err();
        assert_eq!(errors.len(), 1, "errors: {errors:?}");
        errors.into_iter().next().unwrap()
    }

    #[test]
    fn target_downlevels_exponentiation() {
        let js = transpile_js(
            "a.ts",
            "export const x: number = 2 ** 10;\n",
            &target_options("es2015"),
        );
        assert!(js.contains("Math.pow(2, 10)"), "js: {js}");
    }

    #[test]
    fn target_downlevels_optional_chaining() {
        let js = transpile_js(
            "a.ts",
            "export function f(o: { a?: { b?: number } }): number { return o.a?.b ?? 0; }\n",
            &target_options("es2019"),
        );
        assert!(!js.contains("?."), "js: {js}");
        assert!(!js.contains("??"), "js: {js}");
    }

    #[test]
    fn target_downlevels_async_with_runtime_helper() {
        let js = transpile_js(
            "a.ts",
            "export async function f(): Promise<number> { return 1; }\n",
            &target_options("es2016"),
        );
        assert!(!js.contains("async function f"), "js: {js}");
        assert!(js.contains("@oxc-project/runtime"), "js: {js}");
    }

    #[test]
    fn no_target_keeps_modern_syntax() {
        let js = transpile_js("a.ts", "export const x: number = 2 ** 10;\n", &js_options());
        assert!(js.contains("2 ** 10"), "js: {js}");
    }

    #[test]
    fn run_reports_invalid_target() {
        for target in ["es1999", "es5", "chrome58", "node20", "es2015,chrome58"] {
            let err = run(args(&["--emit-js", "--target", target])).unwrap_err();
            assert!(
                err[0].starts_with(&format!("error: unsupported --target \"{target}\"")),
                "{err:?}"
            );
        }
    }

    #[test]
    fn run_accepts_supported_targets() {
        for target in SUPPORTED_TARGETS {
            let err = run(args(&["--target", target])).unwrap_err();
            assert_eq!(
                err,
                vec!["error: at least one of --emit-js or --emit-dts is required".to_string()],
                "target {target}"
            );
        }
    }

    #[test]
    fn run_requires_flag_values() {
        for (flag, value) in [
            ("--target", "a value"),
            ("--helpers-module", "a value"),
            ("--module", "a value"),
            ("--source-root", "a value"),
            ("--source-root-dir", "a directory path"),
            ("--jsx", "a value"),
            ("--jsx-import-source", "a value"),
            ("--jsx-pragma", "a value"),
            ("--jsx-pragma-frag", "a value"),
            ("--cpus", "a positive integer"),
            ("--manifest", "a file path"),
        ] {
            let err = run(args(&["--emit-js", flag])).unwrap_err();
            assert_eq!(err, vec![format!("error: {flag} requires {value}")]);
        }
    }

    fn helpers_options(helpers_module: Option<&str>) -> Options {
        Options {
            helpers_module: helpers_module.map(str::to_string),
            ..target_options("es2016")
        }
    }

    #[test]
    fn helpers_imported_from_default_module() {
        let js = transpile_js(
            "a.ts",
            "export async function f(): Promise<number> { return 1; }\n",
            &helpers_options(None),
        );
        assert!(
            js.contains("\"@oxc-project/runtime/helpers/asyncToGenerator\""),
            "js: {js}"
        );
    }

    #[test]
    fn helpers_module_redirects_helper_imports() {
        let js = transpile_js(
            "a.ts",
            "export async function f(): Promise<number> { return 1; }\n",
            &helpers_options(Some("custom-helpers")),
        );
        assert!(
            js.contains("\"custom-helpers/helpers/asyncToGenerator\""),
            "js: {js}"
        );
        assert!(!js.contains("@oxc-project/runtime"), "js: {js}");
    }

    #[test]
    fn helpers_module_leaves_helperless_output_unchanged() {
        let options = Options {
            helpers_module: Some("custom-helpers".to_string()),
            ..js_options()
        };
        let js = transpile_js("a.ts", "export const x: number = 1;\n", &options);
        assert!(!js.contains("custom-helpers"), "js: {js}");
    }

    #[test]
    fn esm_keeps_esm_syntax() {
        let js = transpile_js(
            "a.ts",
            "import { helper } from \"./b.js\";\nexport const x: number = helper;\n",
            &esm_options(),
        );
        assert!(js.contains("import { helper } from \"./b.js\""), "js: {js}");
        assert!(js.contains("export const x = helper"), "js: {js}");
        assert!(!js.contains("use strict"), "js: {js}");
    }

    #[test]
    fn esm_rejects_export_assignment() {
        let err = transpile_err(
            "a.ts",
            "const x: number = 1;\nexport = x;\n",
            &esm_options(),
        );
        assert!(err.contains("Export assignment cannot be used"), "{err}");
    }

    #[test]
    fn esm_rejects_import_equals() {
        let err = transpile_err(
            "a.ts",
            "import path = require(\"node:path\");\nexport const s: string = path.sep;\n",
            &esm_options(),
        );
        assert!(err.contains("Import assignment cannot be used"), "{err}");
    }

    #[test]
    fn commonjs_transforms_export_assignment() {
        let js = transpile_js(
            "a.cts",
            "const answer: number = 42;\nexport = { answer };\n",
            &commonjs_options(),
        );
        assert!(js.contains("\"use strict\""), "js: {js}");
        assert!(js.contains("module.exports = { answer }"), "js: {js}");
    }

    #[test]
    fn commonjs_transforms_import_equals() {
        let js = transpile_js(
            "a.cts",
            "import path = require(\"node:path\");\nexport = path.sep;\n",
            &commonjs_options(),
        );
        assert!(js.contains("require(\"node:path\")"), "js: {js}");
        assert!(!js.contains("import "), "js: {js}");
    }

    #[test]
    fn commonjs_erases_type_only_imports() {
        let js = transpile_js(
            "a.cts",
            "import type { Dirent } from \"node:fs\";\nexport = (d: Dirent): string => d.name;\n",
            &commonjs_options(),
        );
        assert!(!js.contains("node:fs"), "js: {js}");
        assert!(!js.contains("export {}"), "js: {js}");
    }

    #[test]
    fn commonjs_drops_empty_export() {
        let js = transpile_js(
            "a.cts",
            "const x: number = 1;\nexport = x;\nexport {};\n",
            &commonjs_options(),
        );
        assert!(!js.contains("export {}"), "js: {js}");
        assert!(js.contains("module.exports = x"), "js: {js}");
    }

    // `export {} from "..."` loads its source for side effects: it is a separate AST variant not
    // matched by the empty-export drop, and is rejected like any other ESM syntax.
    #[test]
    fn commonjs_rejects_sourced_empty_export() {
        let err = transpile_single_err(
            "a.cts",
            "const x: number = 1;\nexport = x;\nexport {} from \"./setup.cjs\";\n",
            &commonjs_options(),
        );
        assert!(err.contains("cannot be emitted as CommonJS"), "{err}");
    }

    #[test]
    fn commonjs_rejects_esm_import() {
        let err = transpile_single_err(
            "a.cts",
            "import { x } from \"./b.cjs\";\nexport = x;\n",
            &commonjs_options(),
        );
        assert!(err.contains("cannot be emitted as CommonJS"), "{err}");
    }

    #[test]
    fn commonjs_rejects_esm_export() {
        let err = transpile_single_err(
            "a.cts",
            "export const x: number = 1;\n",
            &commonjs_options(),
        );
        assert!(err.contains("cannot be emitted as CommonJS"), "{err}");
    }

    #[test]
    fn commonjs_rejects_top_level_await() {
        let err = transpile_single_err(
            "a.ts",
            "async function load(n: number): Promise<number> { return n; }\n\
             const value: number = await load(await load(1));\nexport = value;\n",
            &commonjs_options(),
        );
        assert!(
            err.contains("top-level await cannot be emitted as CommonJS"),
            "{err}"
        );
    }

    #[test]
    fn commonjs_rejects_top_level_for_await() {
        let err = transpile_single_err(
            "a.ts",
            "declare const items: AsyncIterable<Promise<number>>;\n\
             for await (const item of items) { await item; }\nexport = 1;\n",
            &commonjs_options(),
        );
        assert!(
            err.contains("top-level await cannot be emitted as CommonJS"),
            "{err}"
        );
    }

    #[test]
    fn commonjs_allows_await_inside_functions() {
        let js = transpile_js(
            "a.cts",
            "async function f(): Promise<number> { return await Promise.resolve(1); }\n\
             const g = async (): Promise<number> => await f();\nexport = g;\n",
            &commonjs_options(),
        );
        assert!(js.contains("module.exports = g"));
    }

    #[test]
    fn commonjs_rejects_top_level_await_using() {
        for init in ["r", "await r"] {
            let err = transpile_single_err(
                "a.ts",
                &format!(
                    "declare const r: AsyncDisposable;\nawait using x = {init};\nexport = x;\n"
                ),
                &commonjs_options(),
            );
            assert!(
                err.contains("top-level await cannot be emitted as CommonJS"),
                "{err}"
            );
        }
    }

    #[test]
    fn commonjs_allows_await_using_inside_functions() {
        let js = transpile_js(
            "a.cts",
            "declare const r: AsyncDisposable;\n\
             async function f(): Promise<void> { await using x = r; }\nexport = f;\n",
            &commonjs_options(),
        );
        assert!(js.contains("module.exports = f"), "js: {js}");
    }

    // import.meta is an expression, not a module-declaration statement, so it is caught via the module
    // record; Node rejects it in CommonJS files. (.ts source: the parser already rejects it in .cts.)
    #[test]
    fn commonjs_rejects_import_meta() {
        let err = transpile_single_err(
            "a.ts",
            "const url: string = import.meta.url;\nexport = url;\n",
            &commonjs_options(),
        );
        assert!(
            err.contains("import.meta cannot be emitted as CommonJS"),
            "{err}"
        );
    }

    #[test]
    fn preserve_keeps_esm_and_omits_use_strict() {
        let js = transpile_js("a.cts", "export const x: number = 1;\n", &js_options());
        assert!(js.contains("export const x = 1"), "js: {js}");
        assert!(!js.contains("use strict"), "js: {js}");
    }

    #[test]
    fn run_rejects_unsupported_module() {
        let err = run(args(&["--emit-js", "--module", "amd"])).unwrap_err();
        assert!(err[0].contains("unsupported --module \"amd\""), "{err:?}");
    }

    #[test]
    fn transpile_strips_types() {
        let js = transpile_js(
            "a.ts",
            "export const x: number = 1;\nexport interface I { a: string }\n",
            &default_options(),
        );
        assert!(js.contains("export const x = 1"), "js: {js}");
        assert!(!js.contains("interface"), "js: {js}");
    }

    // Enum members are evaluated up front: computed numeric members get their constant value and
    // string members get no reverse mapping, matching tsc.
    #[test]
    fn transpile_evaluates_enum_members() {
        let js = transpile_js(
            "a.ts",
            "export enum E { A = \"a\", B = 1, C, D = \"x\" + \"y\" }\n",
            &js_options(),
        );
        assert!(js.contains("E[\"A\"] = \"a\";"), "js: {js}");
        assert!(js.contains("E[E[\"C\"] = 2] = \"C\";"), "js: {js}");
        assert!(js.contains("E[\"D\"] = \"xy\";"), "js: {js}");
        assert!(!js.contains("= \"D\""), "js: {js}");
    }

    #[test]
    fn transpile_emits_declarations() {
        let result = transpile(
            "a.ts",
            "export function add(a: number, b: number): number { return a + b; }\n",
            &default_options(),
        )
        .unwrap();
        let dts = result.dts_code.unwrap();
        assert!(
            dts.contains("export declare function add(a: number, b: number): number"),
            "dts: {dts}"
        );
        assert!(!dts.contains("return"), "dts: {dts}");
    }

    const COMMENTED: &str = "\
/*! legal */
// note
/** Doc for x. */
export const x: number = 1;
";

    #[test]
    fn comments_kept_by_default() {
        let outputs = transpile("a.ts", COMMENTED, &default_options()).unwrap();
        let js = outputs.js_code.unwrap();
        assert!(js.contains("// note"), "js: {js}");
        assert!(js.contains("/** Doc for x. */"), "js: {js}");
        let dts = outputs.dts_code.unwrap();
        assert!(dts.contains("/** Doc for x. */"), "dts: {dts}");
    }

    #[test]
    fn remove_comments_strips_all_but_legal_comments() {
        let options = Options {
            remove_comments: true,
            ..default_options()
        };
        let outputs = transpile("a.ts", COMMENTED, &options).unwrap();
        let js = outputs.js_code.unwrap();
        assert!(js.contains("/*! legal */"), "js: {js}");
        assert!(!js.contains("note"), "js: {js}");
        assert!(!js.contains("Doc for x"), "js: {js}");
        let dts = outputs.dts_code.unwrap();
        assert!(!dts.contains("Doc for x"), "dts: {dts}");
    }

    #[test]
    fn remove_comments_keeps_pure_annotations() {
        let options = Options {
            remove_comments: true,
            ..js_options()
        };
        let js = transpile_js("a.tsx", "export const el = <div />;\n", &options);
        assert!(js.contains("/* @__PURE__ */"), "js: {js}");
    }

    #[test]
    fn strip_internal_omits_internal_declarations() {
        let src =
            "/** @internal */\nexport const secret: number = 1;\nexport const open: number = 2;\n";
        let kept = transpile("a.ts", src, &default_options()).unwrap();
        assert!(kept.dts_code.unwrap().contains("secret"));

        let options = Options {
            strip_internal: true,
            ..default_options()
        };
        let stripped = transpile("a.ts", src, &options).unwrap();
        let dts = stripped.dts_code.unwrap();
        assert!(!dts.contains("secret"), "dts: {dts}");
        assert!(dts.contains("open"), "dts: {dts}");
    }

    // Without the flag, imports left unused after type stripping are elided; with it they are
    // kept verbatim, like tsc's verbatimModuleSyntax. Type-only imports are removed either way.
    #[test]
    fn only_remove_type_imports_keeps_unused_imports() {
        let src = "import { sideEffect } from \"./fx.js\";\nimport type { T } from \"./t.js\";\nexport const x: number = 1;\n";
        let js = transpile_js("a.ts", src, &js_options());
        assert!(!js.contains("./fx.js"), "js: {js}");

        let options = Options {
            only_remove_type_imports: true,
            ..js_options()
        };
        let js = transpile_js("a.ts", src, &options);
        assert!(
            js.contains("import { sideEffect } from \"./fx.js\""),
            "js: {js}"
        );
        assert!(!js.contains("./t.js"), "js: {js}");
    }

    #[test]
    fn transpile_reports_parse_errors() {
        transpile("bad.ts", "const = ;", &default_options()).unwrap_err();
    }

    #[test]
    fn transpile_reports_isolated_declaration_errors() {
        transpile(
            "a.ts",
            "export function f() { return someValue(); }\nfunction someValue() { return 1; }\n",
            &default_options(),
        )
        .unwrap_err();
    }

    #[test]
    fn transpile_removes_class_fields_without_initializer() {
        let js = transpile_js(
            "a.ts",
            "export class C { declared: number; assigned = 1; }\n",
            &default_options(),
        );
        assert!(!js.contains("declared"), "js: {js}");
        assert!(js.contains("assigned = 1"), "js: {js}");
    }

    #[test]
    fn use_define_for_class_fields_keeps_field_definitions() {
        let options = Options {
            use_define_for_class_fields: true,
            ..js_options()
        };
        let js = transpile_js(
            "a.ts",
            "export class C { declared: number; assigned = 1; }\n",
            &options,
        );
        assert!(js.contains("declared"), "js: {js}");
        assert!(js.contains("assigned = 1"), "js: {js}");
    }

    #[test]
    fn source_maps_emitted_when_enabled() {
        let options = Options {
            source_maps: true,
            ..default_options()
        };
        let map = transpile("a.ts", "export const x: number = 1;\n", &options)
            .unwrap()
            .js_map
            .unwrap();
        assert!(map.contains("\"a.ts\""), "map: {map}");
    }

    #[test]
    fn inline_source_maps_produce_data_url() {
        let options = Options {
            inline_source_maps: true,
            ..js_options()
        };
        let outputs = transpile("a.ts", "export const x: number = 1;\n", &options).unwrap();
        let url = outputs.js_map.unwrap();
        assert!(
            url.starts_with("data:application/json;charset=utf-8;base64,"),
            "url: {url}"
        );
    }

    #[test]
    fn source_root_recorded_in_js_and_declaration_maps() {
        let options = Options {
            source_maps: true,
            declaration_maps: true,
            source_root: Some("/src".to_string()),
            ..default_options()
        };
        let outputs = transpile("a.ts", "export const x: number = 1;\n", &options).unwrap();
        for map in [outputs.js_map.unwrap(), outputs.dts_map.unwrap()] {
            assert!(map.contains("\"sourceRoot\":\"/src\""), "map: {map}");
        }
    }

    #[test]
    fn source_root_absent_by_default() {
        let options = Options {
            source_maps: true,
            ..js_options()
        };
        let outputs = transpile("a.ts", "export const x: number = 1;\n", &options).unwrap();
        let map = outputs.js_map.unwrap();
        assert!(!map.contains("sourceRoot"), "map: {map}");
    }

    #[test]
    fn run_source_root_dir_makes_sources_root_relative() {
        let dir = test_dir("run_source_root_dir");
        fs::create_dir_all(dir.join("pkg/src/sub")).unwrap();
        fs::create_dir_all(dir.join("out/sub")).unwrap();
        let src = dir.join("pkg/src/sub/a.ts");
        fs::write(&src, "export const x: number = 1;\n").unwrap();
        let js_out = dir.join("out/sub/a.js");
        run(args(&[
            "--emit-js",
            "--source-maps",
            "--source-root",
            "https://cdn.example/sources/",
            "--source-root-dir",
            dir.join("pkg/src").to_str().unwrap(),
            src.to_str().unwrap(),
            js_out.to_str().unwrap(),
        ]))
        .unwrap();
        let map = read(&dir.join("out/sub/a.js.map"));
        assert!(
            map.contains("\"sourceRoot\":\"https://cdn.example/sources/\""),
            "map: {map}"
        );
        assert!(map.contains("\"sources\":[\"sub/a.ts\"]"), "map: {map}");
    }

    #[test]
    fn run_rejects_source_root_dir_without_source_root() {
        let err = run(args(&[
            "--emit-js",
            "--source-maps",
            "--source-root-dir",
            "src",
        ]))
        .unwrap_err();
        assert_eq!(
            err,
            vec!["error: --source-root-dir requires --source-root".to_string()]
        );
    }

    #[test]
    fn run_rejects_source_maps_with_inline_source_maps() {
        let err = run(args(&[
            "--emit-js",
            "--source-maps",
            "--inline-source-maps",
        ]))
        .unwrap_err();
        assert_eq!(
            err,
            vec![
                "error: --source-maps and --inline-source-maps are mutually exclusive".to_string()
            ]
        );
    }

    #[test]
    fn run_rejects_source_root_without_maps() {
        let err = run(args(&["--emit-js", "--source-root", "/src"])).unwrap_err();
        assert!(
            err[0].starts_with("error: --source-root requires"),
            "{err:?}"
        );
    }

    #[test]
    fn declaration_maps_emitted_when_enabled() {
        let options = Options {
            declaration_maps: true,
            ..default_options()
        };
        let outputs = transpile("a.ts", "export const x: number = 1;\n", &options).unwrap();
        assert!(outputs.js_map.is_none());
        let map = outputs.dts_map.unwrap();
        assert!(map.contains("\"a.ts\""), "map: {map}");
        assert!(!map.contains("\"mappings\":\"\""), "map: {map}");
    }

    #[test]
    fn declaration_maps_not_emitted_by_default() {
        let outputs =
            transpile("a.ts", "export const x: number = 1;\n", &default_options()).unwrap();
        assert!(outputs.dts_map.is_none());
    }

    #[test]
    fn run_rejects_declaration_maps_without_emit_dts() {
        let err = run(args(&["--emit-js", "--declaration-maps"])).unwrap_err();
        assert_eq!(
            err,
            vec!["error: --declaration-maps requires --emit-dts".to_string()]
        );
    }

    #[test]
    fn transpile_plain_js() {
        let result = transpile("a.js", "export const x = 1;\n", &js_options()).unwrap();
        let js = result.js_code.unwrap();
        assert!(js.contains("export const x = 1"), "js: {js}");
        assert!(result.dts_code.is_none());
    }

    #[test]
    fn transpile_transforms_jsx() {
        let js = transpile_js(
            "a.tsx",
            "export const el: object = <div id={1} />;\n",
            &js_options(),
        );
        assert!(js.contains("react/jsx-runtime"), "js: {js}");
        assert!(js.contains("_jsx("), "js: {js}");
        assert!(!js.contains(": object"), "js: {js}");
    }

    #[test]
    fn transpile_transforms_jsx_in_plain_jsx_file() {
        let js = transpile_js(
            "a.jsx",
            "export const el = <div id={1} />;\n",
            &js_options(),
        );
        assert!(js.contains("_jsx("), "js: {js}");
    }

    // The classic runtime compiles JSX to React.createElement calls and imports nothing;
    // providing React is the caller's concern, as with tsc's jsx=react.
    #[test]
    fn jsx_classic_uses_create_element() {
        let options = Options {
            jsx: JsxRuntime::Classic,
            ..js_options()
        };
        let js = transpile_js(
            "a.tsx",
            "export const el: object = <div id={1} />;\n",
            &options,
        );
        assert!(js.contains("React.createElement"), "js: {js}");
        assert!(!js.contains("react/jsx-runtime"), "js: {js}");
        assert!(!js.contains("<div"), "js: {js}");
    }

    #[test]
    fn jsx_import_source_changes_runtime_module() {
        let options = Options {
            jsx_import_source: Some("preact".to_string()),
            ..js_options()
        };
        let js = transpile_js("a.tsx", "export const el = <div />;\n", &options);
        assert!(js.contains("\"preact/jsx-runtime\""), "js: {js}");
        assert!(!js.contains("\"react/jsx-runtime\""), "js: {js}");
    }

    // jsxFactory/jsxFragmentFactory: the classic runtime uses the given pragma, and the pragma's
    // import survives type stripping.
    #[test]
    fn jsx_pragma_changes_factory_and_preserves_pragma_import() {
        let options = Options {
            jsx: JsxRuntime::Classic,
            jsx_pragma: Some("h".to_string()),
            jsx_pragma_frag: Some("Fragment".to_string()),
            ..js_options()
        };
        let js = transpile_js(
            "a.tsx",
            "import { h, Fragment } from \"preact\";\nexport const el = <div><span /></div>;\nexport const frag = <></>;\n",
            &options,
        );
        assert!(js.contains("h(\"div\""), "js: {js}");
        assert!(js.contains("h(Fragment"), "js: {js}");
        assert!(
            js.contains("import { h, Fragment } from \"preact\""),
            "js: {js}"
        );
        assert!(!js.contains("React.createElement"), "js: {js}");
    }

    #[test]
    fn run_rejects_jsx_import_source_with_classic() {
        let err = run(args(&[
            "--emit-js",
            "--jsx",
            "classic",
            "--jsx-import-source",
            "preact",
        ]))
        .unwrap_err();
        assert_eq!(
            err,
            vec!["error: --jsx-import-source requires --jsx automatic".to_string()]
        );
    }

    #[test]
    fn run_rejects_jsx_pragma_with_automatic() {
        let err = run(args(&["--emit-js", "--jsx-pragma", "h"])).unwrap_err();
        assert_eq!(
            err,
            vec!["error: --jsx-pragma and --jsx-pragma-frag require --jsx classic".to_string()]
        );
    }

    #[test]
    fn run_rejects_unsupported_jsx() {
        let err = run(args(&["--emit-js", "--jsx", "react-jsx"])).unwrap_err();
        assert!(
            err[0].contains("unsupported --jsx \"react-jsx\""),
            "{err:?}"
        );
        let err = run(args(&["--emit-js", "--jsx", "preserve"])).unwrap_err();
        assert!(err[0].contains("unsupported --jsx \"preserve\""), "{err:?}");
    }

    // Specifiers are emitted verbatim, like tsc: no filesystem-based resolution of extensionless
    // or directory imports.
    #[test]
    fn transpile_emits_specifiers_verbatim() {
        let dir = test_dir("transpile_verbatim");
        write_file(&dir, "b.ts", "");
        fs::create_dir_all(dir.join("sub")).unwrap();
        write_file(&dir, "sub/index.ts", "");
        let src = dir.join("a.ts");
        let js = transpile_js(
            src.to_str().unwrap(),
            "export * from \"./b\";\nexport * from \"./sub\";\n",
            &js_options(),
        );
        assert!(js.contains("export * from \"./b\""), "js: {js}");
        assert!(js.contains("export * from \"./sub\""), "js: {js}");
        assert!(!js.contains("./b.js"), "js: {js}");
    }

    #[test]
    fn transpile_rewrites_dynamic_import_extension() {
        let dir = test_dir("transpile_dynamic_import_rewrite");
        let options = Options {
            rewrite_extensions: true,
            ..js_options()
        };
        let src = dir.join("a.ts");
        let js = transpile_js(
            src.to_str().unwrap(),
            "export const p = import(\"./b.ts\");\nexport async function f() { return await import(\"./c.mts\"); }\n",
            &options,
        );
        assert!(js.contains("import(\"./b.js\")"), "js: {js}");
        assert!(js.contains("import(\"./c.mjs\")"), "js: {js}");
    }

    // Dynamic imports only get the extension rewrite: extensionless specifiers are not resolved
    // against files on disk, unlike static imports.
    #[test]
    fn transpile_leaves_extensionless_dynamic_import() {
        let dir = test_dir("transpile_dynamic_import_extensionless");
        write_file(&dir, "b.ts", "");
        for rewrite_extensions in [false, true] {
            let options = Options {
                rewrite_extensions,
                ..js_options()
            };
            let src = dir.join("a.ts");
            let js = transpile_js(
                src.to_str().unwrap(),
                "export const p = import(\"./b\");\n",
                &options,
            );
            assert!(js.contains("import(\"./b\")"), "js: {js}");
        }
    }

    #[test]
    fn transpile_leaves_non_literal_dynamic_import() {
        let dir = test_dir("transpile_dynamic_import_non_literal");
        let options = Options {
            rewrite_extensions: true,
            ..js_options()
        };
        let src = dir.join("a.ts");
        let js = transpile_js(
            src.to_str().unwrap(),
            "export function f(name: string) { return import(name); }\n",
            &options,
        );
        assert!(js.contains("import(name)"), "js: {js}");
    }

    #[test]
    fn transpile_rewrites_static_import_extensions() {
        let options = Options {
            rewrite_extensions: true,
            ..js_options()
        };
        let js = transpile_js(
            "a.ts",
            "export { b } from \"./b.ts\";\nexport { c } from \"../c.cts\";\nexport { d } from \"./d.js\";\n",
            &options,
        );
        assert!(js.contains("\"./b.js\""), "js: {js}");
        assert!(js.contains("\"../c.cjs\""), "js: {js}");
        assert!(js.contains("\"./d.js\""), "js: {js}");
    }

    #[test]
    fn transpile_leaves_ts_extension_when_rewrite_disabled() {
        let js = transpile_js("a.ts", "export { b } from \"./b.ts\";\n", &js_options());
        assert!(js.contains("\"./b.ts\""));
    }

    #[test]
    fn transpile_rewrites_bare_specifier_with_slash() {
        let options = Options {
            rewrite_extensions: true,
            ..js_options()
        };
        let js = transpile_js("a.ts", "export { x } from \"pkg/x.ts\";\n", &options);
        assert!(js.contains("\"pkg/x.js\""));
    }

    #[test]
    fn transpile_reports_semantic_errors() {
        transpile("a.ts", "const a = 1;\nconst a = 2;\n", &default_options()).unwrap_err();
    }

    const DECORATED: &str = "\
function dec(_target: unknown, _key?: string): void {}
export class C {
  @dec
  method(x: string | null): void {}
}
";

    fn decorator_options() -> Options {
        Options {
            experimental_decorators: true,
            ..js_options()
        }
    }

    #[test]
    fn decorators_kept_without_experimental_decorators() {
        let js = transpile_js("a.ts", DECORATED, &js_options());
        assert!(js.contains("@dec"), "js: {js}");
        assert!(!js.contains("_decorate"), "js: {js}");
    }

    #[test]
    fn experimental_decorators_emit_legacy_helper_calls() {
        let js = transpile_js("a.ts", DECORATED, &decorator_options());
        assert!(!js.contains("@dec"), "js: {js}");
        assert!(js.contains("_decorate([dec]"), "js: {js}");
        assert!(
            js.contains("@oxc-project/runtime/helpers/decorate"),
            "js: {js}"
        );
        assert!(!js.contains("design:"), "js: {js}");
    }

    #[test]
    fn experimental_decorators_use_helpers_module() {
        let options = Options {
            helpers_module: Some("custom-helpers".to_string()),
            ..decorator_options()
        };
        let js = transpile_js("a.ts", DECORATED, &options);
        assert!(js.contains("custom-helpers/helpers/decorate"), "js: {js}");
        assert!(!js.contains("@oxc-project/runtime"), "js: {js}");
    }

    #[test]
    fn emit_decorator_metadata_records_design_types() {
        let options = Options {
            emit_decorator_metadata: true,
            ..decorator_options()
        };
        let js = transpile_js("a.ts", DECORATED, &options);
        assert!(
            js.contains("_decorateMetadata(\"design:type\", Function)"),
            "js: {js}"
        );
        assert!(
            js.contains("_decorateMetadata(\"design:paramtypes\", [Object])"),
            "js: {js}"
        );
        assert!(
            js.contains("_decorateMetadata(\"design:returntype\", void 0)"),
            "js: {js}"
        );
    }

    // With strictNullChecks off, `string | null` is just string to tsc, so the metadata records
    // String rather than the Object it uses for unions.
    #[test]
    fn no_strict_null_checks_unwraps_nullable_metadata() {
        let options = Options {
            emit_decorator_metadata: true,
            no_strict_null_checks: true,
            ..decorator_options()
        };
        let js = transpile_js("a.ts", DECORATED, &options);
        assert!(
            js.contains("_decorateMetadata(\"design:paramtypes\", [String])"),
            "js: {js}"
        );
    }

    #[test]
    fn run_rejects_metadata_without_experimental_decorators() {
        let err = run(args(&["--emit-js", "--emit-decorator-metadata"])).unwrap_err();
        assert_eq!(
            err,
            vec!["error: --emit-decorator-metadata requires --experimental-decorators".to_string()]
        );
    }

    #[test]
    fn transpile_supports_mts_and_cts_sources() {
        let result =
            transpile("a.mts", "export const x: number = 1;\n", &default_options()).unwrap();
        assert!(result.js_code.unwrap().contains("export const x = 1"));
        assert!(result.dts_code.unwrap().contains("declare const x: number"));

        let result =
            transpile("a.cts", "export const y: number = 2;\n", &default_options()).unwrap();
        assert!(result.js_code.unwrap().contains("y = 2"));
        assert!(result.dts_code.is_some());
    }

    #[test]
    fn run_rejects_unknown_flag() {
        let err = run(args(&["--emit-js", "--sourcemap", "a.ts", "a.js"])).unwrap_err();
        assert_eq!(err, vec!["error: unknown flag \"--sourcemap\"".to_string()]);
    }

    #[test]
    fn run_expands_one_shot_flagfile() {
        let dir = worker_test_dir("one_shot_flagfile");
        let src = write_file(&dir.0, "a.ts", "export const value: number = 7;\n");
        let out = dir.0.join("out/a.js");
        let flags = dir.0.join("flags.params");
        fs::write(
            &flags,
            format!(
                "--emit-js\n--source-maps\n--\n{}\n{}\n",
                src.display(),
                out.display()
            ),
        )
        .unwrap();

        run(std::iter::once(format!("@{}", flags.display()))).unwrap();
        assert!(fs::read_to_string(&out).unwrap().contains("value = 7"));
        assert!(out.with_extension("js.map").exists());
    }

    #[test]
    fn run_requires_emit_flag() {
        let err = run(args(&[])).unwrap_err();
        assert_eq!(
            err,
            vec!["error: at least one of --emit-js or --emit-dts is required".to_string()]
        );
    }

    #[test]
    fn run_requires_positive_cpu_count() {
        for value in ["0", "-1", "many"] {
            let err = run(args(&["--emit-js", "--cpus", value])).unwrap_err();
            assert_eq!(
                err,
                vec![format!(
                    "error: --cpus must be a positive integer, got \"{value}\""
                )]
            );
        }
    }

    #[test]
    fn run_reports_unreadable_manifest() {
        let dir = test_dir("run_missing_manifest");
        let err = run_in(&dir, &["--emit-js", "--manifest"], ["missing.txt"]).unwrap_err();
        assert!(err[0].starts_with("error: cannot read manifest"), "{err:?}");
    }

    #[test]
    fn run_rejects_entries_missing_enabled_output_paths() {
        let dir = test_dir("run_misaligned");
        write_file(&dir, "a.ts", "export const x = 1;\n");
        let err = run_in(&dir, &["--emit-js", "--emit-dts"], ["a.ts", "a.js"]).unwrap_err();
        assert!(err[0].contains("expected entries of 3 lines"), "{err:?}");
    }

    #[test]
    fn run_transpiles_manifest_entries() {
        let dir = test_dir("run_manifest");
        let src = write_file(&dir, "a.ts", "export const x: number = 1;\n");
        let js_out = dir.join("out/a.js");
        let dts_out = dir.join("out/a.d.ts");
        write_file(
            &dir,
            "manifest.txt",
            &format!(
                "{}\n{}\n{}\n",
                src.display(),
                js_out.display(),
                dts_out.display()
            ),
        );
        run_in(
            &dir,
            &["--emit-js", "--emit-dts", "--manifest"],
            ["manifest.txt"],
        )
        .unwrap();
        assert!(read(&js_out).contains("export const x = 1"));
        assert!(read(&dts_out).contains("declare const x: number"));
    }

    #[test]
    fn run_transpiles_positional_entries() {
        let dir = test_dir("run_positional");
        write_file(&dir, "a.ts", "export const x: number = 1;\n");
        run_in(&dir, &["--emit-js"], ["a.ts", "a.out.js"]).unwrap();
        assert!(read(&dir.join("a.out.js")).contains("export const x = 1"));
    }

    #[test]
    fn run_transpiles_multiple_entries_with_requested_cpu_count() {
        let dir = test_dir("run_parallel");
        write_file(&dir, "first.ts", "export const first: number = 1;\n");
        write_file(&dir, "second.ts", "export const second: number = 2;\n");
        run_in(
            &dir,
            &["--emit-js", "--cpus", "2"],
            ["first.ts", "out/first.js", "second.ts", "out/second.js"],
        )
        .unwrap();
        assert!(read(&dir.join("out/first.js")).contains("export const first = 1"));
        assert!(read(&dir.join("out/second.js")).contains("export const second = 2"));
    }

    #[test]
    fn run_reports_parallel_errors_in_manifest_order() {
        let dir = test_dir("run_parallel_error_order");
        let mut paths = Vec::new();
        for i in 0..6 {
            write_file(&dir, &format!("{i}.ts"), "export const x: number = ;\n");
            paths.push(format!("{i}.ts"));
            paths.push(format!("out/{i}.js"));
        }
        let err = run_in(&dir, &["--emit-js", "--cpus", "2"], &paths).unwrap_err();
        let reported: Vec<_> = err
            .iter()
            .filter_map(|e| e.split('/').last()?.split(':').next().map(str::to_string))
            .collect();
        let expected: Vec<_> = (0..6).map(|i| format!("{i}.ts")).collect();
        assert_eq!(reported, expected, "{err:?}");
    }

    #[test]
    fn run_skips_entries_with_empty_output_path() {
        let dir = test_dir("run_empty_dts");
        let src = write_file(&dir, "a.js", "export const x = 1;\n");
        let js_out = dir.join("out/a.js");
        write_file(
            &dir,
            "manifest.txt",
            &format!("{}\n{}\n\n", src.display(), js_out.display()),
        );
        run_in(
            &dir,
            &["--emit-js", "--emit-dts", "--manifest"],
            ["manifest.txt"],
        )
        .unwrap();
        assert!(read(&js_out).contains("export const x = 1"));
        assert!(!dir.join("out/a.d.ts").exists());
    }

    // Declaration files are never transpile entries: matching tsc, they are inputs to the type
    // checker, not emitted outputs.
    #[test]
    fn run_rejects_declaration_file_entries() {
        let dir = test_dir("run_dts_rejected");
        for name in ["a.d.ts", "a.d.mts", "a.d.cts"] {
            let src = write_file(&dir, name, "export declare const x: number;\n");
            let dts_out = dir.join(format!("out/{name}"));
            write_file(
                &dir,
                "manifest.txt",
                &format!("{}\n\n{}\n", src.display(), dts_out.display()),
            );
            let err = run_in(
                &dir,
                &["--emit-js", "--emit-dts", "--manifest"],
                ["manifest.txt"],
            )
            .unwrap_err();
            assert!(err[0].contains("produces no outputs"), "{err:?}");
            assert!(!dts_out.exists());
        }
    }

    #[test]
    fn run_writes_external_source_map_with_relative_source_path() {
        let dir = test_dir("run_source_maps");
        write_file(&dir, "a.ts", "export const x: number = 1;\n");
        run_in(&dir, &["--emit-js", "--source-maps"], ["a.ts", "out/a.js"]).unwrap();
        let js = read(&dir.join("out/a.js"));
        assert!(
            js.ends_with("= 1;\n//# sourceMappingURL=a.js.map"),
            "js: {js}"
        );
        let map = read(&dir.join("out/a.js.map"));
        assert!(map.contains("\"sources\":[\"../a.ts\"]"), "map: {map}");
    }

    #[test]
    fn run_embeds_inline_source_map() {
        let dir = test_dir("run_inline_source_maps");
        let src = dir.join("a.ts");
        fs::write(&src, "export const x: number = 1;\n").unwrap();
        let js_out = dir.join("out/a.js");
        run(args(&[
            "--emit-js",
            "--inline-source-maps",
            src.to_str().unwrap(),
            js_out.to_str().unwrap(),
        ]))
        .unwrap();
        let js = read(&js_out);
        assert!(
            js.contains("\n//# sourceMappingURL=data:application/json;charset=utf-8;base64,"),
            "js: {js}"
        );
        assert!(!dir.join("out/a.js.map").exists());
    }

    #[test]
    fn run_writes_declaration_map_relative_to_declaration_dir() {
        let dir = test_dir("run_declaration_maps");
        write_file(&dir, "a.ts", "export const x: number = 1;\n");
        fs::create_dir_all(dir.join("types")).unwrap();
        run_in(
            &dir,
            &["--emit-js", "--emit-dts", "--declaration-maps"],
            ["a.ts", "out/a.js", "types/a.d.ts"],
        )
        .unwrap();
        assert!(!dir.join("out/a.js.map").exists());
        assert!(!read(&dir.join("out/a.js")).contains("sourceMappingURL"));
        let dts = read(&dir.join("types/a.d.ts"));
        assert!(
            dts.ends_with("//# sourceMappingURL=a.d.ts.map"),
            "dts: {dts}"
        );
        let map = read(&dir.join("types/a.d.ts.map"));
        assert!(map.contains("\"sources\":[\"../a.ts\"]"), "map: {map}");
    }

    #[test]
    fn path_relative_to_walks_up_to_common_ancestor() {
        assert_eq!(
            path_relative_to(Path::new("main.ts"), Path::new(".")),
            PathBuf::from("main.ts")
        );
        assert_eq!(
            path_relative_to(
                Path::new("pkg/src/a.ts"),
                Path::new("bazel-out/bin/pkg/dist")
            ),
            PathBuf::from("../../../../pkg/src/a.ts")
        );
        assert_eq!(
            path_relative_to(Path::new("pkg/src/a.ts"), Path::new("pkg/src")),
            PathBuf::from("a.ts")
        );
        assert_eq!(
            path_relative_to(Path::new("pkg/src/a.ts"), Path::new("pkg/dist/sub")),
            PathBuf::from("../../src/a.ts")
        );
    }

    #[test]
    fn run_writes_successful_entries_while_aggregating_errors() {
        let dir = test_dir("run_error_aggregation");
        write_file(&dir, "bad1.ts", "const = ;");
        write_file(&dir, "bad2.ts", "const = ;");
        write_file(&dir, "good.ts", "export const x = 1;\n");
        let err = run_in(
            &dir,
            &["--emit-js"],
            [
                "bad1.ts",
                "out/bad1.js",
                "bad2.ts",
                "out/bad2.js",
                "good.ts",
                "out/good.js",
            ],
        )
        .unwrap_err();
        assert!(err.len() >= 2, "errors: {err:?}");
        assert!(dir.join("out/good.js").exists());
    }

    #[test]
    fn run_writes_js_maps_and_declarations_before_later_errors() {
        let dir = test_dir("run_streams_all_output_kinds");
        write_file(&dir, "good.ts", "export const x: number = 1;\n");
        write_file(&dir, "bad.ts", "const = ;");
        let err = run_in(
            &dir,
            &["--emit-js", "--emit-dts", "--source-maps"],
            [
                "good.ts",
                "out/good.js",
                "out/good.d.ts",
                "bad.ts",
                "out/bad.js",
                "out/bad.d.ts",
            ],
        )
        .unwrap_err();

        assert!(!err.is_empty(), "errors: {err:?}");
        assert!(dir.join("out/good.js").exists());
        assert!(dir.join("out/good.js.map").exists());
        assert!(dir.join("out/good.d.ts").exists());
    }

    #[test]
    fn run_reports_unwritable_output() {
        let dir = test_dir("run_unwritable_output");
        write_file(&dir, "a.ts", "export const x: number = 1;\n");
        write_file(&dir, "blocker", "");
        let err = run_in(&dir, &["--emit-js"], ["a.ts", "blocker/a.js"]).unwrap_err();
        assert!(err[0].starts_with("error: cannot write"), "{err:?}");
    }

    #[test]
    fn run_does_not_create_output_directories() {
        let dir = test_dir("run_missing_output_dir");
        write_file(&dir, "a.ts", "export const x: number = 1;\n");
        let err = run_in(&dir, &["--emit-js"], ["a.ts", "missing/a.js"]).unwrap_err();
        assert!(err[0].starts_with("error: cannot write"), "{err:?}");
        assert!(!dir.join("missing").exists());
    }

    #[test]
    fn run_aggregates_read_errors_across_entries() {
        let dir = test_dir("run_read_error_aggregation");
        write_file(&dir, "bad.ts", "const = ;");
        let err = run_in(
            &dir,
            &["--emit-js"],
            ["missing.ts", "out/missing.js", "bad.ts", "out/bad.js"],
        )
        .unwrap_err();
        assert!(err.len() >= 2, "errors: {err:?}");
        assert!(err[0].contains("cannot read"), "errors: {err:?}");
    }
}
