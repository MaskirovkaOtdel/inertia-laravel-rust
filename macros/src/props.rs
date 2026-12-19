use proc_macro2::{Span, TokenStream, TokenTree};
use quote::{ToTokens, quote, quote_spanned};
use syn::ext::IdentExt;
use syn::parse::{ParseStream, Parser};
use syn::{Expr, Ident, LitStr, Token, braced};

/// Expand `$crate; entries`: the path to the `inertia` crate, then the props.
pub fn expand(input: TokenStream) -> syn::Result<TokenStream> {
    let mut tokens = input.into_iter();
    let krate: TokenStream = tokens
        .by_ref()
        .take_while(|token| !matches!(token, TokenTree::Punct(punct) if punct.as_char() == ';'))
        .collect();
    let entries = entries.parse2(tokens.collect())?;

    // A mixed-site name can't capture or shadow a `props` of the caller's...
    let props = Ident::new("props", Span::mixed_site());
    // Only the entries that can insert a prop need the binding mutable: an
    // empty conditional inserts nothing, and a `mut` nothing mutates through
    // would warn as `unused_mut` in the caller's crate...
    let mutable = entries.iter().any(Entry::inserts).then(|| quote!(mut));
    let inserts = entries.iter().map(|entry| entry.insert(&krate, &props));

    Ok(quote! {{
        let #mutable #props = #krate::Props::new();
        #(#inserts)*
        #props
    }})
}

enum Entry {
    /// A variable by name, which is borrowed, or `name => value`.
    Named(Ident, Option<Expr>),
    /// `"name" => value`, for keys that aren't identifiers.
    Quoted(LitStr, Expr),
    If(If),
}

struct If {
    condition: Expr,
    then: Vec<Entry>,
    otherwise: Option<Else>,
}

enum Else {
    If(Box<If>),
    Entries(Vec<Entry>),
}

fn entries(input: ParseStream) -> syn::Result<Vec<Entry>> {
    let mut entries = Vec::new();

    while !input.is_empty() {
        if input.peek(Token![if]) {
            entries.push(Entry::If(conditional(input)?));
        } else {
            entries.push(entry(input)?);
        }

        // The comma between entries is optional after every kind of entry,
        // as it has always been after an `if` entry: requiring it there
        // would break the comma-less conditional form, so no entry kind
        // requires it...
        input.parse::<Option<Token![,]>>()?;
    }

    Ok(entries)
}

fn entry(input: ParseStream) -> syn::Result<Entry> {
    if input.peek(LitStr) {
        let key = input.parse()?;
        input.parse::<Token![=>]>()?;

        return Ok(Entry::Quoted(key, input.parse()?));
    }

    let name: Ident = input.parse().map_err(|error| {
        syn::Error::new(
            error.span(),
            "expected a prop: `name`, `name => value` or `\"name\" => value`",
        )
    })?;

    if input.peek(Token![:]) {
        return Err(syn::Error::new(input.span(), format!("write `{name} => value`")));
    }

    if input.parse::<Option<Token![=>]>>()?.is_some() {
        return Ok(Entry::Named(name, Some(input.parse()?)));
    }

    Ok(Entry::Named(name, None))
}

fn conditional(input: ParseStream) -> syn::Result<If> {
    input.parse::<Token![if]>()?;
    let condition = input.call(Expr::parse_without_eager_brace)?;
    let then = block(input)?;

    let otherwise = match input.parse::<Option<Token![else]>>()? {
        None => None,
        Some(_) if input.peek(Token![if]) => Some(Else::If(Box::new(conditional(input)?))),
        Some(_) => Some(Else::Entries(block(input)?)),
    };

    Ok(If {
        condition,
        then,
        otherwise,
    })
}

fn block(input: ParseStream) -> syn::Result<Vec<Entry>> {
    let content;
    braced!(content in input);

    entries(&content)
}

impl Entry {
    /// Whether expanding this entry can insert a prop. An `if` entry whose
    /// branches hold no inserting entry - an empty conditional - cannot.
    fn inserts(&self) -> bool {
        match self {
            Self::Named(..) | Self::Quoted(..) => true,
            Self::If(conditional) => conditional.inserts(),
        }
    }

    fn insert(&self, krate: &TokenStream, props: &Ident) -> TokenStream {
        match self {
            Self::Named(name, value) => {
                let key = LitStr::new(&name.unraw().to_string(), name.span());
                // Shorthand borrows, as `data!` does, so the caller keeps the variable...
                let value = value.as_ref().map_or_else(
                    || quote_spanned!(name.span()=> #krate::__private::shorthand(&#name)),
                    ToTokens::to_token_stream,
                );

                quote!(#props.insert(#key, #value);)
            }
            Self::Quoted(key, value) => quote!(#props.insert(#key, #value);),
            Self::If(conditional) => conditional.insert(krate, props),
        }
    }
}

impl If {
    /// Whether any branch of this conditional holds an inserting entry.
    fn inserts(&self) -> bool {
        self.then.iter().any(Entry::inserts)
            || self.otherwise.as_ref().is_some_and(|otherwise| match otherwise {
                Else::If(conditional) => conditional.inserts(),
                Else::Entries(entries) => entries.iter().any(Entry::inserts),
            })
    }

    fn insert(&self, krate: &TokenStream, props: &Ident) -> TokenStream {
        let condition = &self.condition;
        let then = self.then.iter().map(|entry| entry.insert(krate, props));
        let otherwise = self.otherwise.as_ref().map(|otherwise| match otherwise {
            Else::If(conditional) => {
                let conditional = conditional.insert(krate, props);
                quote!(else #conditional)
            }
            Else::Entries(entries) => {
                let entries = entries.iter().map(|entry| entry.insert(krate, props));
                quote!(else { #(#entries)* })
            }
        });

        quote!(if #condition { #(#then)* } #otherwise)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(input: TokenStream) -> String {
        expand(quote!(::inertia; #input)).unwrap_err().to_string()
    }

    fn expanded(input: TokenStream) -> String {
        expand(quote!(::inertia; #input)).unwrap().to_string()
    }

    #[test]
    fn colons_suggest_arrows() {
        assert_eq!(error(quote!(user: 1)), "write `user => value`");
    }

    #[test]
    fn entries_need_a_name() {
        assert_eq!(
            error(quote!(1 => 2)),
            "expected a prop: `name`, `name => value` or `\"name\" => value`"
        );
    }

    #[test]
    fn conditions_need_a_block_of_props() {
        assert_eq!(error(quote!(if admin stats)), "expected curly braces");
    }

    #[test]
    fn commas_are_optional_after_every_entry() {
        // The comma after an `if` entry was always optional while the other
        // entry kinds required one; every kind now accepts both forms...
        for input in [
            quote!(if a { x }, y => 1),
            quote!(if a { x } y => 1),
            quote!(if a { x } else { y }, z => 1),
            quote!(x => 1, if a { y },),
            quote!(x => 1, y => 2),
            quote!(x => 1 y => 2),
            quote!("a" => 1, "b" => 2),
            quote!("a" => 1 "b" => 2),
        ] {
            expand(quote!(::inertia; #input)).unwrap();
        }
    }

    #[test]
    fn empty_conditionals_do_not_make_props_mutable() {
        // An entry that inserts nothing must not generate a `mut` nothing
        // mutates through: that warned as `unused_mut` in the caller's crate.
        assert!(!expanded(quote!(if a {})).contains("let mut props"));
        assert!(
            !expanded(quote!(if a {
            } else {
            }))
            .contains("let mut props")
        );
        assert!(
            !expanded(quote!(if a {
                if b {}
            }))
            .contains("let mut props")
        );
        assert!(
            expanded(quote!(if a {
                x
            }))
            .contains("let mut props")
        );
        assert!(
            expanded(quote!(if a {
            } else {
                x
            }))
            .contains("let mut props")
        );
        assert!(expanded(quote!(x => 1)).contains("let mut props"));
    }
}
