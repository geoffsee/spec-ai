//! Procedural macros for OpenTelemetry + dataflow graph instrumentation.
//!
//! This crate provides [`macro@dataflow_span`], a single-source-of-truth attribute
//! macro that emits both OpenTelemetry-compliant `tracing` span attributes and
//! structured `spec_ai.dataflow.*` metadata consumed by `spec_ai_otel::dataflow`.

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    Attribute, Expr, GenericArgument, Ident, Item, ItemFn, ItemMod, LitStr, Meta, Path,
    PathArguments, ReturnType, Stmt, Token, Type, bracketed, parenthesized, parse_macro_input,
};

const VALID_KINDS: &[&str] = &["internal", "client", "server", "producer", "consumer"];
const VALID_FLOWS: &[&str] = &["feedforward", "recurrent", "boundary", "ambiguous"];
const VALID_EDGE_KINDS: &[&str] = &["feedforward", "recurrent", "boundary"];

#[derive(Clone, Default)]
struct DataflowArgs {
    crate_path: Option<Path>,
    name: Option<LitStr>,
    kind: Option<LitStr>,
    flow: Option<LitStr>,
    parent: Option<LitStr>,
    edges: Option<Vec<LitStr>>,
    reads: Option<Vec<LitStr>>,
    writes: Option<Vec<LitStr>>,
    state: Option<LitStr>,
    trigger: Option<LitStr>,
    attrs: Vec<(LitStr, Expr)>,
}

impl DataflowArgs {
    fn merge_from_module(
        &self,
        module_args: &DataflowArgs,
        module_name: &str,
        mod_span: Span,
    ) -> Self {
        let mut merged = self.clone();
        if merged.crate_path.is_none() {
            merged.crate_path = module_args.crate_path.clone();
        }
        if merged.kind.is_none() {
            merged.kind = module_args.kind.clone();
        }
        if merged.flow.is_none() {
            merged.flow = module_args.flow.clone();
        }
        if merged.parent.is_none() {
            merged.parent = Some(
                module_args
                    .parent
                    .clone()
                    .unwrap_or_else(|| LitStr::new(module_name, mod_span)),
            );
        }
        if merged.state.is_none() {
            merged.state = module_args.state.clone();
        }
        if merged.trigger.is_none() {
            merged.trigger = module_args.trigger.clone();
        }
        if merged.edges.is_none() {
            merged.edges = module_args.edges.clone();
        }
        if merged.reads.is_none() {
            merged.reads = module_args.reads.clone();
        }
        if merged.writes.is_none() {
            merged.writes = module_args.writes.clone();
        }
        if !module_args.attrs.is_empty() {
            let mut combined = module_args.attrs.clone();
            for (k, v) in &merged.attrs {
                if let Some(existing) = combined.iter_mut().find(|(ek, _)| ek.value() == k.value())
                {
                    *existing = (k.clone(), v.clone());
                } else {
                    combined.push((k.clone(), v.clone()));
                }
            }
            merged.attrs = combined;
        }
        merged
    }
}

fn parse_string_list(input: ParseStream<'_>) -> syn::Result<Vec<LitStr>> {
    let content;
    bracketed!(content in input);
    let items: Punctuated<LitStr, Token![,]> =
        content.parse_terminated(|s| s.parse::<LitStr>(), Token![,])?;
    Ok(items.into_iter().collect())
}

fn parse_attr_key(input: ParseStream<'_>) -> syn::Result<LitStr> {
    if input.peek(LitStr) {
        return input.parse();
    }
    let first: Ident = input.parse()?;
    let span = first.span();
    let mut key = first.to_string();
    while input.peek(Token![.]) {
        let _dot: Token![.] = input.parse()?;
        let seg: Ident = input.parse()?;
        key.push('.');
        key.push_str(&seg.to_string());
    }
    Ok(LitStr::new(&key, span))
}

fn parse_extra_attrs(input: ParseStream<'_>) -> syn::Result<Vec<(LitStr, Expr)>> {
    let content;
    parenthesized!(content in input);
    let mut pairs = Vec::new();
    while !content.is_empty() {
        let key = parse_attr_key(&content)?;
        let _eq: Token![=] = content.parse()?;
        let value: Expr = content.parse()?;
        pairs.push((key, value));
        if content.peek(Token![,]) {
            let _comma: Token![,] = content.parse()?;
        } else {
            break;
        }
    }
    Ok(pairs)
}

fn validate_one_of(lit: &LitStr, allowed: &[&str], field: &str) -> syn::Result<()> {
    let val = lit.value();
    if allowed.contains(&val.as_str()) {
        Ok(())
    } else {
        Err(syn::Error::new(
            lit.span(),
            format!(
                "invalid `{field}` value `{val}`; expected one of: {}",
                allowed.join(", ")
            ),
        ))
    }
}

fn validate_list_item(lit: &LitStr, label: &str) -> syn::Result<()> {
    let val = lit.value();
    if val.contains(',') {
        return Err(syn::Error::new(
            lit.span(),
            format!("{label} must not contain `,`: `{val}`"),
        ));
    }
    if val.trim().is_empty() {
        return Err(syn::Error::new(
            lit.span(),
            format!("{label} must not be empty"),
        ));
    }
    Ok(())
}

fn validate_edge_spec(lit: &LitStr) -> syn::Result<()> {
    validate_list_item(lit, "edge specification")?;
    let val = lit.value();
    let trimmed = val.trim();
    if let Some((prefix, target)) = trimmed.split_once(':') {
        if !VALID_EDGE_KINDS.contains(&prefix) {
            return Err(syn::Error::new(
                lit.span(),
                format!(
                    "invalid edge kind `{prefix}` in `{val}`; expected one of: {}",
                    VALID_EDGE_KINDS.join(", ")
                ),
            ));
        }
        if target.trim().is_empty() {
            return Err(syn::Error::new(
                lit.span(),
                format!("edge target must not be empty in `{val}`"),
            ));
        }
    }
    Ok(())
}

impl Parse for DataflowArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self::default();

        while !input.is_empty() {
            if input.peek(Token![crate]) {
                let kw: Token![crate] = input.parse()?;
                let _eq: Token![=] = input.parse()?;
                let path: Path = input.parse()?;
                if args.crate_path.replace(path).is_some() {
                    return Err(syn::Error::new(kw.span(), "duplicate `crate` argument"));
                }
                if input.peek(Token![,]) {
                    let _comma: Token![,] = input.parse()?;
                } else if !input.is_empty() {
                    return Err(input.error("expected `,` between `#[dataflow_span]` arguments"));
                }
                continue;
            }

            let key: Ident = input.parse()?;
            let key_str = key.to_string();

            match key_str.as_str() {
                "name" => {
                    let _eq: Token![=] = input.parse()?;
                    let lit: LitStr = input.parse()?;
                    if args.name.replace(lit).is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate `name` argument"));
                    }
                },
                "kind" => {
                    let _eq: Token![=] = input.parse()?;
                    let lit: LitStr = input.parse()?;
                    validate_one_of(&lit, VALID_KINDS, "kind")?;
                    if args.kind.replace(lit).is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate `kind` argument"));
                    }
                },
                "flow" => {
                    let _eq: Token![=] = input.parse()?;
                    let lit: LitStr = input.parse()?;
                    validate_one_of(&lit, VALID_FLOWS, "flow")?;
                    if args.flow.replace(lit).is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate `flow` argument"));
                    }
                },
                "parent" => {
                    let _eq: Token![=] = input.parse()?;
                    let lit: LitStr = input.parse()?;
                    if args.parent.replace(lit).is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate `parent` argument"));
                    }
                },
                "edges" => {
                    let _eq: Token![=] = input.parse()?;
                    let list = parse_string_list(input)?;
                    for item in &list {
                        validate_edge_spec(item)?;
                    }
                    args.edges.get_or_insert_with(Vec::new).extend(list);
                },
                "reads" => {
                    let _eq: Token![=] = input.parse()?;
                    let list = parse_string_list(input)?;
                    for item in &list {
                        validate_list_item(item, "state key")?;
                    }
                    args.reads.get_or_insert_with(Vec::new).extend(list);
                },
                "writes" => {
                    let _eq: Token![=] = input.parse()?;
                    let list = parse_string_list(input)?;
                    for item in &list {
                        validate_list_item(item, "state key")?;
                    }
                    args.writes.get_or_insert_with(Vec::new).extend(list);
                },
                "state" => {
                    let _eq: Token![=] = input.parse()?;
                    let lit: LitStr = input.parse()?;
                    if args.state.replace(lit).is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate `state` argument"));
                    }
                },
                "trigger" => {
                    let _eq: Token![=] = input.parse()?;
                    let lit: LitStr = input.parse()?;
                    if args.trigger.replace(lit).is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate `trigger` argument"));
                    }
                },
                "attrs" => {
                    args.attrs.extend(parse_extra_attrs(input)?);
                },
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "unknown `#[dataflow_span]` argument `{other}`; expected one of: \
                             crate, name, kind, flow, parent, edges, reads, writes, state, trigger, attrs"
                        ),
                    ));
                },
            }

            if input.peek(Token![,]) {
                let _comma: Token![,] = input.parse()?;
            } else if !input.is_empty() {
                return Err(input.error("expected `,` between `#[dataflow_span]` arguments"));
            }
        }

        Ok(args)
    }
}

fn replace_impl_trait_with_infer(ty: &Type) -> Type {
    let mut cloned = ty.clone();
    rewrite_impl_trait_in_place(&mut cloned);
    cloned
}

fn rewrite_impl_trait_in_place(ty: &mut Type) {
    match ty {
        Type::ImplTrait(impl_trait) => {
            *ty = Type::Infer(syn::TypeInfer {
                underscore_token: Token![_](impl_trait.impl_token.span),
            });
        },
        Type::Array(t) => rewrite_impl_trait_in_place(&mut t.elem),
        Type::Group(t) => rewrite_impl_trait_in_place(&mut t.elem),
        Type::Paren(t) => rewrite_impl_trait_in_place(&mut t.elem),
        Type::Ptr(t) => rewrite_impl_trait_in_place(&mut t.elem),
        Type::Reference(t) => rewrite_impl_trait_in_place(&mut t.elem),
        Type::Slice(t) => rewrite_impl_trait_in_place(&mut t.elem),
        Type::Tuple(t) => {
            for elem in &mut t.elems {
                rewrite_impl_trait_in_place(elem);
            }
        },
        Type::Path(t) => {
            for seg in &mut t.path.segments {
                rewrite_path_arguments(&mut seg.arguments);
            }
        },
        _ => {},
    }
}

fn rewrite_path_arguments(arguments: &mut PathArguments) {
    match arguments {
        PathArguments::AngleBracketed(ab) => {
            for arg in &mut ab.args {
                match arg {
                    GenericArgument::Type(inner) => rewrite_impl_trait_in_place(inner),
                    GenericArgument::AssocType(assoc) => rewrite_impl_trait_in_place(&mut assoc.ty),
                    _ => {},
                }
            }
        },
        PathArguments::Parenthesized(p) => {
            for input in &mut p.inputs {
                rewrite_impl_trait_in_place(input);
            }
            if let ReturnType::Type(_, out) = &mut p.output {
                rewrite_impl_trait_in_place(out);
            }
        },
        PathArguments::None => {},
    }
}

/// Detects `Box::pin(async [move] { ... })` as emitted by `#[async_trait]` and
/// returns the instrumented tail expression wrapping the inner async block.
fn try_instrument_async_trait_tail(
    stmts: &[Stmt],
    crate_path: &proc_macro2::TokenStream,
) -> Option<proc_macro2::TokenStream> {
    let (last, prefix) = stmts.split_last()?;
    let Stmt::Expr(Expr::Call(call), None) = last else {
        return None;
    };
    let Expr::Path(func_path) = &*call.func else {
        return None;
    };
    let segs: Vec<String> = func_path
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    let is_box_pin =
        segs.len() >= 2 && segs[segs.len() - 2] == "Box" && segs[segs.len() - 1] == "pin";
    if !is_box_pin || call.args.len() != 1 {
        return None;
    }
    let arg = call.args.first()?;
    if !matches!(arg, Expr::Async(_)) {
        return None;
    }
    let call_func = &call.func;
    if prefix.is_empty() {
        Some(quote! {
            #call_func(#crate_path::__macro_support::Instrument::instrument(
                #arg,
                __spec_ai_span,
            ))
        })
    } else {
        Some(quote! {
            let _spec_ai_prefix_guard = __spec_ai_span.enter();
            #(#prefix)*
            ::core::mem::drop(_spec_ai_prefix_guard);
            #call_func(#crate_path::__macro_support::Instrument::instrument(
                #arg,
                __spec_ai_span,
            ))
        })
    }
}

fn expand_fn(func: ItemFn, args: &DataflowArgs) -> proc_macro2::TokenStream {
    let crate_path = match &args.crate_path {
        Some(p) => quote! { #p },
        None => quote! { ::spec_ai_otel },
    };
    let fn_ident = &func.sig.ident;
    let fn_name_str = fn_ident.to_string();
    let span_name = args
        .name
        .as_ref()
        .map(LitStr::value)
        .unwrap_or_else(|| fn_name_str.clone());
    let otel_kind = args
        .kind
        .as_ref()
        .map(LitStr::value)
        .unwrap_or_else(|| "internal".to_string());
    let flow_kind = args
        .flow
        .as_ref()
        .map(LitStr::value)
        .unwrap_or_else(|| "feedforward".to_string());

    let mut fields: Vec<proc_macro2::TokenStream> = vec![
        quote! { "otel.name" = #span_name },
        quote! { "otel.kind" = #otel_kind },
        quote! { "otel.status_code" = #crate_path::__macro_support::tracing::field::Empty },
        quote! { "code.function.name" = ::core::concat!(::core::module_path!(), "::", #fn_name_str) },
        quote! { "spec_ai.dataflow.kind" = #flow_kind },
        quote! { "spec_ai.dataflow.truncated" = #crate_path::__macro_support::tracing::field::Empty },
    ];

    if let Some(parent) = &args.parent {
        let parent_val = parent.value();
        fields.push(quote! { "spec_ai.dataflow.parent" = #parent_val });
    }
    if let Some(edges) = args.edges.as_deref().filter(|v| !v.is_empty()) {
        let edges_csv = edges
            .iter()
            .map(LitStr::value)
            .collect::<Vec<_>>()
            .join(",");
        fields.push(quote! { "spec_ai.dataflow.edges" = #edges_csv });
    }
    if let Some(reads) = args.reads.as_deref().filter(|v| !v.is_empty()) {
        let reads_csv = reads
            .iter()
            .map(LitStr::value)
            .collect::<Vec<_>>()
            .join(",");
        fields.push(quote! { "spec_ai.dataflow.reads" = #reads_csv });
    }
    if let Some(writes) = args.writes.as_deref().filter(|v| !v.is_empty()) {
        let writes_csv = writes
            .iter()
            .map(LitStr::value)
            .collect::<Vec<_>>()
            .join(",");
        fields.push(quote! { "spec_ai.dataflow.writes" = #writes_csv });
    }
    if let Some(state) = &args.state {
        let state_val = state.value();
        fields.push(quote! { "spec_ai.dataflow.state" = #state_val });
    }
    if let Some(trigger) = &args.trigger {
        let trigger_val = trigger.value();
        fields.push(quote! { "spec_ai.dataflow.trigger" = #trigger_val });
    }
    for (attr_key, attr_expr) in &args.attrs {
        let key_str = attr_key.value();
        fields.push(quote! { #key_str = #attr_expr });
    }

    let span_expr = quote! {
        #crate_path::__macro_support::tracing::info_span!(
            #span_name,
            #(#fields),*
        )
    };

    let attrs = &func.attrs;
    let vis = &func.vis;
    let sig = &func.sig;
    let block = &func.block;

    if sig.asyncness.is_some() {
        let stmts = &block.stmts;
        let ret_hint = match &sig.output {
            ReturnType::Type(_, ty) if !matches!(**ty, Type::ImplTrait(_)) => {
                let hint_ty = replace_impl_trait_with_infer(ty);
                quote! {
                    #[allow(unreachable_code, clippy::diverging_sub_expression)]
                    if false {
                        let __spec_ai_ret: #hint_ty = ::core::unreachable!();
                        return __spec_ai_ret;
                    }
                }
            },
            _ => quote! {},
        };
        quote! {
            #(#attrs)*
            #vis #sig {
                let __spec_ai_span = #span_expr;
                #crate_path::__macro_support::Instrument::instrument(
                    async move {
                        #ret_hint
                        #(#stmts)*
                    },
                    __spec_ai_span,
                )
                .await
            }
        }
    } else if let Some(instrumented_body) =
        try_instrument_async_trait_tail(&block.stmts, &crate_path)
    {
        quote! {
            #(#attrs)*
            #vis #sig {
                let __spec_ai_span = #span_expr;
                #instrumented_body
            }
        }
    } else {
        quote! {
            #(#attrs)*
            #vis #sig {
                let __spec_ai_span = #span_expr;
                let _spec_ai_guard = __spec_ai_span.enter();
                #block
            }
        }
    }
}

fn is_dataflow_span_attr(attr: &Attribute) -> bool {
    attr.path()
        .segments
        .last()
        .is_some_and(|seg| seg.ident == "dataflow_span")
}

fn parse_child_dataflow_attr(attr: &Attribute) -> syn::Result<DataflowArgs> {
    match &attr.meta {
        Meta::Path(_) => Ok(DataflowArgs::default()),
        Meta::List(list) => list.parse_args::<DataflowArgs>(),
        Meta::NameValue(_) => Err(syn::Error::new(
            attr.span(),
            "`#[dataflow_span]` expects `#[dataflow_span]` or `#[dataflow_span(...)]`",
        )),
    }
}

fn expand_mod(mut module: ItemMod, args: &DataflowArgs) -> syn::Result<proc_macro2::TokenStream> {
    let mod_span = module.ident.span();
    let mod_name = args
        .name
        .as_ref()
        .map(LitStr::value)
        .unwrap_or_else(|| module.ident.to_string());

    let Some((_, items)) = &mut module.content else {
        return Err(syn::Error::new(
            mod_span,
            "`#[dataflow_span]` on `mod` requires an inline module body `mod name { ... }`",
        ));
    };

    let flow_val = args
        .flow
        .as_ref()
        .map(LitStr::value)
        .unwrap_or_else(|| "feedforward".to_string());
    let kind_val = args
        .kind
        .as_ref()
        .map(LitStr::value)
        .unwrap_or_else(|| "internal".to_string());
    let parent_tokens = match &args.parent {
        Some(p) => {
            let v = p.value();
            quote! { ::core::option::Option::Some(#v) }
        },
        None => quote! { ::core::option::Option::None },
    };
    let state_tokens = match &args.state {
        Some(s) => {
            let v = s.value();
            quote! { ::core::option::Option::Some(#v) }
        },
        None => quote! { ::core::option::Option::None },
    };

    let crate_path = match &args.crate_path {
        Some(p) => quote! { #p },
        None => quote! { ::spec_ai_otel },
    };

    let descriptor: Item = syn::parse2(quote! {
        #[allow(dead_code)]
        pub const DATAFLOW_MODULE_DESCRIPTOR: #crate_path::dataflow::ModuleDataflowDescriptor =
            #crate_path::dataflow::ModuleDataflowDescriptor {
                name: #mod_name,
                flow: #flow_val,
                otel_kind: #kind_val,
                parent: #parent_tokens,
                state: #state_tokens,
            };
    })?;

    let mut transformed_items = Vec::with_capacity(items.len() + 1);
    transformed_items.push(descriptor);

    for item in items.drain(..) {
        match item {
            Item::Fn(mut child_fn) if child_fn.sig.constness.is_none() => {
                let mut child_args = DataflowArgs::default();
                let mut remaining_attrs = Vec::with_capacity(child_fn.attrs.len());
                for attr in child_fn.attrs.drain(..) {
                    if is_dataflow_span_attr(&attr) {
                        child_args = parse_child_dataflow_attr(&attr)?;
                    } else {
                        remaining_attrs.push(attr);
                    }
                }
                child_fn.attrs = remaining_attrs;

                let merged = child_args.merge_from_module(args, &mod_name, mod_span);
                let expanded_tokens = expand_fn(child_fn, &merged);
                let expanded_item: Item = syn::parse2(expanded_tokens)?;
                transformed_items.push(expanded_item);
            },
            other => transformed_items.push(other),
        }
    }

    *items = transformed_items;
    Ok(quote! { #module })
}

/// Instruments a function (`fn` or `async fn`) or inline module (`mod name { ... }`)
/// so that it emits both OpenTelemetry semantic-convention span attributes and
/// `spec_ai.dataflow.*` metadata from a single source of truth.
///
/// # Arguments
///
/// * `name = "..."` — Optional span/node name (defaults to the function or module name).
/// * `kind = "internal" | "client" | "server" | "producer" | "consumer"` — OpenTelemetry
///   `otel.kind` (defaults to `"internal"`).
/// * `flow = "feedforward" | "recurrent" | "boundary" | "ambiguous"` — Dataflow kind
///   emitted as `spec_ai.dataflow.kind` (defaults to `"feedforward"`).
/// * `parent = "..."` — Optional logical parent component (`spec_ai.dataflow.parent`).
/// * `edges = ["feedforward:target_a", "recurrent:target_b"]` — Optional typed outgoing
///   edges (`spec_ai.dataflow.edges`).
/// * `reads = ["state_a", ...]` / `writes = ["state_b", ...]` — Optional state accesses
///   (`spec_ai.dataflow.reads` / `spec_ai.dataflow.writes`).
/// * `state = "..."` / `trigger = "..."` — Optional persistent state and transition trigger
///   (`spec_ai.dataflow.state` / `spec_ai.dataflow.trigger`).
/// * `attrs(key = expr, ...)` — Optional extra OpenTelemetry semantic-convention attributes.
#[proc_macro_attribute]
pub fn dataflow_span(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as DataflowArgs);
    let parsed_item = parse_macro_input!(item as Item);

    let output = match parsed_item {
        Item::Fn(func) => Ok(expand_fn(func, &args)),
        Item::Mod(module) => expand_mod(module, &args),
        other => Err(syn::Error::new(
            other.span(),
            "`#[dataflow_span]` can only be applied to functions (`fn`/`async fn`) or inline modules (`mod foo { ... }`)",
        )),
    };

    match output {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_commas_in_edges_reads_and_writes() {
        let edge_err = syn::parse_str::<DataflowArgs>(r#"edges = ["feedforward:a,b"]"#)
            .err()
            .expect("comma in edge must fail");
        assert!(edge_err.to_string().contains("must not contain `,`"));

        let read_err = syn::parse_str::<DataflowArgs>(r#"reads = ["cache,disk"]"#)
            .err()
            .expect("comma in reads must fail");
        assert!(read_err.to_string().contains("must not contain `,`"));

        let write_err = syn::parse_str::<DataflowArgs>(r#"writes = ["a,b"]"#)
            .err()
            .expect("comma in writes must fail");
        assert!(write_err.to_string().contains("must not contain `,`"));
    }

    #[test]
    fn explicit_empty_list_overrides_module_defaults() {
        let module_args = syn::parse_str::<DataflowArgs>(
            r#"reads = ["cache"], writes = ["store"], edges = ["feedforward:next"]"#,
        )
        .expect("valid module args");
        let child_explicit_empty =
            syn::parse_str::<DataflowArgs>(r#"reads = [], writes = [], edges = []"#)
                .expect("valid child args");
        let child_omitted = syn::parse_str::<DataflowArgs>("").expect("valid empty args");

        let merged_cleared =
            child_explicit_empty.merge_from_module(&module_args, "m", Span::call_site());
        assert_eq!(merged_cleared.reads.as_ref().map(Vec::len), Some(0));
        assert_eq!(merged_cleared.writes.as_ref().map(Vec::len), Some(0));
        assert_eq!(merged_cleared.edges.as_ref().map(Vec::len), Some(0));

        let merged_inherited =
            child_omitted.merge_from_module(&module_args, "m", Span::call_site());
        assert_eq!(merged_inherited.reads.as_ref().map(Vec::len), Some(1));
        assert_eq!(merged_inherited.writes.as_ref().map(Vec::len), Some(1));
        assert_eq!(merged_inherited.edges.as_ref().map(Vec::len), Some(1));
    }
}
