//! `#[gpui::test]` for `wtm-coffee`. A crate of its own because Rust asks that
//! of attribute macros.

use proc_macro::{TokenStream, TokenTree};

/// Turns `fn name(cx: &mut TestAppContext) { .. }` into a test that runs with
/// an app of its own.
#[proc_macro_attribute]
pub fn test(_args: TokenStream, item: TokenStream) -> TokenStream {
    let mut before = TokenStream::new();
    let mut rest = item.clone().into_iter();
    for token in rest.by_ref() {
        if matches!(&token, TokenTree::Ident(word) if word.to_string() == "fn") {
            break;
        }
        before.extend([token]);
    }
    let Some(TokenTree::Ident(name)) = rest.next() else {
        return "compile_error!(\"#[gpui::test] goes on a function\");"
            .parse()
            .expect("valid tokens");
    };
    // `before` has the other attributes, such as `#[should_panic]`. They are
    // needed on the outer function only.
    format!(
        "#[::core::prelude::v1::test] {before} fn {name}() {{ {item} gpui::run_test({name}); }}"
    )
    .parse()
    .expect("valid tokens")
}
