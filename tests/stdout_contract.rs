use std::{fs, path::Path};
use syn::{
    ExprCall, ExprPath, ItemFn, Macro,
    visit::{self, Visit},
};

#[derive(Default)]
struct Writers {
    owners: Vec<String>,
    owner: String,
}

impl<'ast> Visit<'ast> for Writers {
    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        let previous = std::mem::replace(&mut self.owner, item.sig.ident.to_string());
        visit::visit_item_fn(self, item);
        self.owner = previous;
    }

    fn visit_expr_call(&mut self, expr: &'ast ExprCall) {
        if let syn::Expr::Path(ExprPath { path, .. }) = expr.func.as_ref()
            && path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "stdout")
        {
            self.owners.push(self.owner.clone());
        }
        visit::visit_expr_call(self, expr);
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        if mac
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "print" || segment.ident == "println")
        {
            self.owners.push(self.owner.clone());
        }
        visit::visit_macro(self, mac);
    }
}

fn inspect(path: &Path, owners: &mut Vec<(String, String)>) {
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            inspect(&entry.unwrap().path(), owners);
        }
    } else if path.extension().is_some_and(|ext| ext == "rs") {
        let ast = syn::parse_file(&fs::read_to_string(path).unwrap()).unwrap();
        let mut writers = Writers::default();
        writers.visit_file(&ast);
        owners.extend(
            writers
                .owners
                .into_iter()
                .map(|fn_name| (path.display().to_string(), fn_name)),
        );
    }
}

#[test]
fn only_the_envelope_writer_and_raw_stdio_relay_can_open_stdout() {
    let mut actual = Vec::new();
    inspect(Path::new("src"), &mut actual);
    actual.sort();
    assert_eq!(
        actual,
        [
            ("src/cli/output.rs".into(), "emit".into()),
            ("src/runtime.rs".into(), "stdio_relay".into())
        ]
    );
}

#[test]
fn ast_lint_detects_an_unapproved_stdout_writer() {
    let ast = syn::parse_file("fn stray() { println!(\"oops\"); std::io::stdout(); }").unwrap();
    let mut writers = Writers::default();
    writers.visit_file(&ast);
    assert_eq!(writers.owners, ["stray", "stray"]);
}
