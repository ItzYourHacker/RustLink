use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_codegen::Codegen;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use oxc_transformer::{TransformOptions, Transformer};
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::{CatchResultExt, Context, Ctx, Error, Module, Object, Runtime, module::Declared};

const PROLOGUE: &str =
    "globalThis.process = { env: JSON.parse(__env), cwd: () => __cwd, argv: [], platform: 'linux', versions: {} };";

struct FileResolver;

impl Resolver for FileResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        if name == "node:process" || name == "process" {
            return Ok(String::from("node:process"));
        }
        let path = Path::new(name);
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else if name.starts_with('.') {
            Path::new(base).parent().unwrap_or(Path::new("/")).join(path)
        } else {
            return Err(Error::new_resolving(base, name));
        };
        resolved
            .canonicalize()
            .map(|path| path.to_string_lossy().into_owned())
            .map_err(|_| Error::new_resolving(base, name))
    }
}

struct FileLoader;

impl Loader for FileLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let source = if name == "node:process" {
            String::from("export default globalThis.process;")
        } else {
            let text = std::fs::read_to_string(name).map_err(|_| Error::new_loading(name))?;
            strip_types(Path::new(name), &text).map_err(|reason| Error::new_loading_message(name, reason))?
        };
        Module::declare(ctx.clone(), name, source)
    }
}

pub fn strip_types(path: &Path, source: &str) -> Result<String, String> {
    let kind = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts()).with_module(true);
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, kind).parse();
    if let Some(error) = parsed.diagnostics.first() {
        return Err(error.to_string());
    }
    let mut program = parsed.program;
    let scoping = SemanticBuilder::new().build(&program).semantic.into_scoping();
    let options = TransformOptions::default();
    Transformer::new(&allocator, path, &options).build_with_scoping(scoping, &mut program);
    Ok(Codegen::new().build(&program).code)
}

pub fn has_module_syntax(path: &Path, source: &str) -> bool {
    let kind = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs()).with_module(true);
    Parser::new(&Allocator::default(), source, kind)
        .parse()
        .module_record
        .is_some_and(|record| record.has_module_syntax)
}

pub fn evaluate(path: &Path) -> Result<Option<String>, String> {
    let path: PathBuf = path.canonicalize().map_err(|error| error.to_string())?;
    let runtime = Runtime::new().map_err(|error| error.to_string())?;
    runtime.set_loader(FileResolver, FileLoader);
    let context = Context::full(&runtime).map_err(|error| error.to_string())?;
    let environment: serde_json::Map<String, serde_json::Value> =
        std::env::vars().map(|(key, value)| (key, value.into())).collect();
    let environment = serde_json::Value::Object(environment).to_string();
    let directory = std::env::current_dir().map(|path| path.to_string_lossy().into_owned()).unwrap_or_default();

    context.with(|ctx| {
        let run = || -> rquickjs::Result<Option<String>> {
            ctx.globals().set("__env", environment.as_str())?;
            ctx.globals().set("__cwd", directory.as_str())?;
            ctx.eval::<(), _>(PROLOGUE)?;
            let module = Module::import(&ctx, path.to_string_lossy().into_owned())?;
            let namespace: Object<'_> = module.finish()?;
            let mut exported: rquickjs::Value<'_> = namespace.get("default")?;
            if exported.is_undefined() || exported.is_null() {
                exported = namespace.get("config")?;
            }
            if !exported.is_object() || exported.is_array() {
                return Ok(None);
            }
            ctx.json_stringify(exported)?.map(|text| text.to_string()).transpose()
        };
        run().catch(&ctx).map_err(|error| error.to_string())
    })
}
