//! Model selection, favorites, and usage alerts.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use opencode_api::generated::{AgentID, ModelInfo, ModelInfoStatus, ProviderInfo};
use opencode_api::js::locale_compare;
use opencode_local::model_pref::Model;
use opencode_ui::fuzzy;
use opencode_ui::keymap::Slash;
use opencode_ui::select::SelectAction;

use crate::local::{Local, ModelIndex};
use crate::prelude::*;

pub fn is_free(model: &ModelInfo) -> bool {
    !model.cost.is_empty() && model.cost.iter().all(|cost| cost.input == 0.0)
}

/// An option of the model list before it becomes a select row.
struct Row {
    value: Model,
    provider_name: String,
    title: String,
    category: Category,
    favorite: bool,
    free: bool,
    /// A favorite when the dialog opened: first among search results (`prioritizeFavorites`).
    priority: bool,
    /// The position in the recent models, or `usize::MAX`: ranks search results.
    recent: usize,
    /// The line of facts shown under the list while the row is highlighted (`facts`).
    facts: String,
    /// The model's variant IDs.
    variants: Vec<String>,
    /// The model's family and its title without version numbers: the newer and older versions of a model share it.
    version: Option<String>,
}

enum Category {
    None,
    Provider,
    Free,
}

impl Row {
    fn provider_id(&self) -> &str {
        &self.value.provider_id
    }

    fn provider_name(&self) -> &str {
        &self.provider_name
    }

    fn category(&self) -> Option<&str> {
        match self.category {
            Category::None => None,
            Category::Provider => Some(self.provider_name()),
            Category::Free => Some("Free"),
        }
    }
}

const REUSE_CATALOG_ROWS: usize = 256;

/// Exact immutable owners for the rows and search targets. An old owner
/// cannot be confused with a new catalog at a reused address.
#[derive(Clone)]
struct CatalogOwners {
    models: Rc<ModelIndex>,
    providers: Option<Arc<[ProviderInfo]>>,
}

struct CatalogIdentity {
    owners: CatalogOwners,
    favorites: Vec<Model>,
    recents: Vec<Model>,
}

impl CatalogIdentity {
    fn same_owners(&self, models: &Rc<ModelIndex>, providers: Option<&Arc<[ProviderInfo]>>) -> bool {
        Rc::ptr_eq(&self.owners.models, models) && match (&self.owners.providers, providers) {
            (Some(old), Some(next)) => Arc::ptr_eq(old, next),
            (None, None) => true,
            _ => false,
        }
    }
}

/// The model list of one catalog: built when the dialog opens and again when the catalog, the favorites or the
/// recents change, and searched on each keystroke.
struct Catalog {
    identity: Option<Box<CatalogIdentity>>,
    connected: bool,
    favorites: Vec<SelectOption<Model>>,
    recents: Vec<SelectOption<Model>>,
    /// Every row, in list order.
    rows: Vec<Row>,
    /// The rows' titles, categories, model IDs and provider IDs, prepared for search.
    targets: fuzzy::Targets<4>,
    /// The rows' provider names and IDs, for the left side of a `provider/model` search.
    providers: fuzzy::Targets<2>,
    /// Variant IDs of the displayed models, prepared only on the first multiword query.
    known_variants: OnceCell<HashSet<String>>,
    /// Ranked row indices and the requested variant from the last variant search.
    picked: RefCell<Option<(Box<[usize]>, String)>>,
    current: Option<Model>,
    /// The groups whose older versions show, by category; kept while the dialog is open.
    expanded: Rc<RefCell<HashSet<String>>>,
    muted: Color,
    marker: Color,
}

fn variant_key<'a>(id: &'a str, scratch: &'a mut String) -> &'a str {
    if !id.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return id;
    }
    scratch.clear();
    scratch.push_str(id);
    scratch.make_ascii_lowercase();
    scratch
}

fn known_variants(rows: &[Row]) -> HashSet<String> {
    let mut known = HashSet::new();
    let mut scratch = String::new();
    for id in rows.iter().flat_map(|row| &row.variants) {
        let key = variant_key(id, &mut scratch);
        if !known.contains(key) {
            known.insert(key.to_owned());
        }
    }
    known
}

/// The provider order, copied from the desktop app's `popularProviders`
/// (`packages/app/src/providers/catalog/order.ts`); other providers follow by name.
const POPULAR_PROVIDERS: &[&str] = &[
    "opencode-go",
    "opencode",
    "google-ai-plan",
    "openai",
    "anthropic",
    "claude-agent",
    "github-copilot",
    "google",
    "openrouter",
    "vercel",
];

/// Compare ASCII case without allocating; callers lowercase non-ASCII first.
fn lowercase_prefix(text: &str, prefix: &str) -> bool {
    text.as_bytes().get(..prefix.len()).is_some_and(|part| part.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn squash(text: &str) -> impl Iterator<Item = char> {
    text.chars().filter(|c| c.is_alphanumeric()).map(|c| c.to_ascii_lowercase())
}

/// The tier of a search match, best first: the lowercase `search` names the
/// row's provider (its name or ID starts with it); the title starts with it, or each of its words starts a title word;
/// the title contains it once punctuation and spaces are dropped; any other match.
fn tier(row: &Row, search: &str, compact_search: &OnceCell<String>, compact_title: &mut String) -> u8 {
    if [row.provider_name(), row.provider_id()].iter().any(|name| {
        if name.is_ascii() { lowercase_prefix(name, search) } else { name.to_lowercase().starts_with(search) }
    }) {
        return 0;
    }
    // Case folding ASCII needs no owned title. Unicode still uses the full lowercase
    // conversion, including contextual rules such as the Greek final sigma.
    let lowered = (!row.title.is_ascii()).then(|| row.title.to_lowercase());
    let title = lowered.as_deref().unwrap_or(&row.title);
    let words = title.split(|c: char| !c.is_alphanumeric() && c != '.').filter(|word| !word.is_empty());
    if lowercase_prefix(title, search)
        || search.split_whitespace().all(|part| words.clone().any(|word| lowercase_prefix(word, part)))
    {
        return 1;
    }
    compact_title.clear();
    compact_title.extend(squash(title));
    if compact_title.contains(compact_search.get_or_init(|| squash(search).collect()).as_str()) {
        return 2;
    }
    3
}

pub fn show(local: &Rc<Local>, integration: Option<String>) {
    open(local, integration, String::new());
}

/// The options the model dialog lists for `query` when it opens now; for tests.
pub fn options(local: &Local, query: &str) -> Vec<SelectOption<Model>> {
    Catalog::new(local, None, &local.favorite(), Color::TRANSPARENT).options(query)
}

fn open(local: &Rc<Local>, integration: Option<String>, filter: String) {
    local.dialogs.replace(
        bind!(local, |local, cx| {
            build(cx, &local, integration.clone(), &filter)
        }, else View::new(&cx.app)),
        None,
        // The line of facts under the list fits on one line at Large, so the list does not move as the highlight does.
        DialogOptions::new(DialogSize::Large),
    );
}

fn build(cx: &Rc<opencode_ui::dialog::DialogCx>, local: &Rc<Local>, integration: Option<String>, filter: &str) -> View {
    // Favoriting does not reorder the list until the dialog is reopened, which a build in a new theme is not.
    let favorites = Rc::new(local.favorite());
    let saved = favorites.clone();
    let favorites_at_open = cx.keep(move || saved.clone()).unwrap_or(favorites);
    let (marker, muted) = (cx.theme.text.formfield.selected, cx.theme.text.muted);
    let catalog: Rc<RefCell<Option<Catalog>>> = Rc::default();
    let expanded: Rc<RefCell<HashSet<String>>> = Rc::default();
    let options: select::Options<Model> = {
        let (integration, catalog, expanded) = (integration.clone(), catalog.clone(), expanded.clone());
        Rc::new(bind!(local, |local, query: &str| {
            let mut catalog = catalog.borrow_mut();
            let catalog = catalog.get_or_insert_with(|| {
                Catalog::new(&local, integration.as_deref(), &favorites_at_open, marker)
                    .expanding(expanded.clone(), muted)
            });
            catalog.options(query)
        }))
    };
    // The select's handle, for Enter on a `+N more` row, which lists the group's older versions in place.
    let select: Rc<RefCell<Option<select::Select<Model>>>> = Rc::default();
    let title = integration
        .as_deref()
        .and_then(|id| local.integration(id))
        .filter(|item| !item.name.is_empty())
        .map_or("Select model".to_owned(), |item| item.name);
    let connected = local.connected();
    let mut props = SelectProps::dynamic(title, options.clone());
    props.flat = true;
    props.skip_filter = true;
    props.current = local.current();
    props.search_in_title = true;
    props.title_placeholder = Some("Search models".to_owned());
    props.on_select = Some(Rc::new({
        let (catalog, select, options) = (catalog.clone(), select.clone(), options.clone());
        bind!(local, |local, option: &SelectOption<Model>| {
            if option.value.model_id.is_empty() {
                expanded.borrow_mut().insert(option.value.provider_id.clone());
                let handle = select.borrow().clone();
                if let Some(handle) = handle {
                    handle.set_options(options(&handle.filter()));
                }
                return;
            }
            let picked = catalog.borrow().as_ref().and_then(|catalog| catalog.picked_variant(&option.value));
            match picked {
                Some(variant) => choose_variant(&local, &option.value, &variant),
                None => choose(&local, &option.value),
            }
        })
    }));
    let favorite_title = bind!(local, |local, option: Option<&SelectOption<Model>>| {
        let favorite = option.is_some_and(|option| local.is_favorite(&option.value));
        String::from(if favorite { "unfavorite" } else { "favorite" })
    }, else String::from("favorite"));
    props.actions = vec![SelectAction {
        title: Rc::new(favorite_title),
        ..SelectAction::new("model.dialog.favorite", "Favorite", {
            // A `+N more` row is no model.
            bind!(local, |local, option: &SelectOption<Model>| if !option.value.model_id.is_empty() {
                local.toggle_favorite(&option.value)
            })
        })
    }];
    let (view, handle) = select::select(cx, props);
    select.replace(Some(handle.clone()));
    // `on_select` holds `select`; closing takes the select out, which ends the cycle.
    cx.on_close(opentui::keymap::Disposer::new(move || drop(select.take())));
    if !filter.is_empty() && !cx.rebuilt() {
        handle.set_filter(filter);
    }

    // Refresh the rows as the catalog, the favorites, or the connections change. When the connected state would
    // change the footer, the dialog opens again with the same filter.
    let reopened = Rc::new(Cell::new(false));
    cx.on_close(local.subscribe(bind!(local, |local| {
        if reopened.get() {
            return;
        }
        let connected_now = local.connected();
        if connected_now != connected {
            reopened.set(true);
            let integration = integration.clone();
            let again = local.clone();
            let filter = handle.filter();
            local.app.defer(move |_| open(&again, integration, filter));
            return;
        }
        if !catalog.borrow().as_ref().is_some_and(|catalog| catalog.same_inputs(&local, connected_now)) {
            catalog.take();
        }
        // Preserve the select's options effect, including selection resets.
        handle.set_options(options(&handle.filter()));
    })));
    view
}

impl Catalog {
    fn new(local: &Local, integration: Option<&str>, favorites_at_open: &[Model], marker: Color) -> Self {
        let index = local.model_index();
        if let Some(index) = index.as_ref().filter(|index| index.models().len() >= REUSE_CATALOG_ROWS) {
            let owners = CatalogOwners { models: index.clone(), providers: local.provider_snapshot() };
            return Self::of(local, Some(index), owners.providers.as_deref().unwrap_or_default(),
                integration, favorites_at_open, marker, Some(owners.clone()));
        }
        local.providers(|providers| Self::of(local, index.as_deref(), providers, integration, favorites_at_open, marker, None))
    }

    fn same_inputs(&self, local: &Local, connected: bool) -> bool {
        if self.connected != connected {
            return false;
        }
        let Some(identity) = &self.identity else { return false };
        let Some(models) = local.model_index() else { return false };
        let providers = local.provider_snapshot();
        identity.same_owners(&models, providers.as_ref())
            && identity.favorites == local.favorite()
            && identity.recents == local.recent()
            && self.current == local.current()
    }

    fn of(
        local: &Local,
        index: Option<&ModelIndex>,
        providers: &[ProviderInfo],
        integration: Option<&str>,
        favorites_at_open: &[Model],
        marker: Color,
        owners: Option<CatalogOwners>,
    ) -> Self {
        let connected = local.connected();
        let favorite_now = local.favorite();
        let recents = local.recent();
        fn key(item: &Model) -> (&str, &str) {
            (item.provider_id.as_str(), item.model_id.as_str())
        }
        let favorite_now_set: HashSet<(&str, &str)> = favorite_now.iter().map(key).collect();
        let priority_set: HashSet<(&str, &str)> = favorites_at_open.iter().map(key).collect();
        let providers_by_id: HashMap<&str, &ProviderInfo> =
            providers.iter().map(|provider| (provider.id.0.as_str(), provider)).collect();
        let provider_of = |id: &str| providers_by_id.get(id).copied();
        let provider_name = |id: &str| provider_of(id).map_or_else(|| id.to_owned(), |provider| provider.name.clone());
        let (mut favorite_options, mut recent_options) = match index {
            Some(index) if connected && integration.is_none() => {
                let option = |item: &Model, category: &str| {
                    let model = index.get(&item.provider_id, &item.model_id)?;
                    let mut option = SelectOption::new(model.name.clone(), Model::new(&model.provider_id.0, &model.id))
                        .description(provider_name(&model.provider_id.0))
                        .category(category);
                    marked(&mut option, favorite_now_set.contains(&key(item)), marker);
                    Some(option)
                };
                let favorites = favorites_at_open.iter().filter_map(|item| option(item, "Favorites")).collect();
                let recents = recents
                    .iter()
                    .filter(|item| !priority_set.contains(&key(item)))
                    .filter_map(|item| option(item, "Recent"))
                    .collect();
                (favorites, recents)
            }
            _ => (Vec::new(), Vec::new()),
        };

        // OpenCode's own free models get their own group at the end of the list instead of joining "OpenCode".
        let free_group =
            |model: &ModelInfo| integration.is_none() && model.provider_id.0 == "opencode" && is_free(model);
        let mut rows: Vec<Row> = index
            .map(ModelIndex::models)
            .unwrap_or_default()
            .iter()
            .filter(|model| !matches!(model.status, ModelInfoStatus::Deprecated))
            .filter(|model| {
                integration.is_none_or(|id| {
                    model.provider_id.0 == id
                        || provider_of(&model.provider_id.0)
                            .and_then(|provider| provider.integration_id.as_ref())
                            .is_some_and(|item| item.0 == id)
                })
            })
            .map(|model| {
                let model_key = (model.provider_id.0.as_str(), model.id.as_str());
                Row {
                    value: Model::new(&model.provider_id.0, &model.id),
                    provider_name: provider_name(&model.provider_id.0),
                    title: model.name.clone(),
                    category: if !connected {
                        Category::None
                    } else if free_group(model) {
                        Category::Free
                    } else {
                        Category::Provider
                    },
                    favorite: favorite_now_set.contains(&model_key),
                    free: is_free(model),
                    priority: priority_set.contains(&model_key),
                    recent: recents.iter().position(|item| key(item) == model_key).unwrap_or(usize::MAX),
                    facts: facts(model),
                    variants: model.variants.iter().map(|variant| variant.id.clone()).collect(),
                    version: model.family.as_ref().map(|family| format!("{family}\n{}", unversioned(&model.name))),
                }
            })
            .collect();
        if connected {
            let rank = |row: &Row| {
                POPULAR_PROVIDERS.iter().position(|id| *id == row.provider_id()).unwrap_or(POPULAR_PROVIDERS.len())
            };
            rows.sort_by(|a, b| {
                rank(a).cmp(&rank(b)).then_with(|| locale_compare(a.provider_name(), b.provider_name()))
            });
        } else {
            rows.sort_by_key(|row| !row.free);
        }
        populate_pinned_facts(&rows, &mut favorite_options, &mut recent_options);
        let targets = fuzzy::Targets::new(&rows, |row| {
            let ids = [row.value.model_id.as_str(), row.provider_id()].map(Some);
            [Some(row.title.as_str()), row.category(), ids[0], ids[1]]
        });
        let providers = fuzzy::Targets::new(&rows, |row| [Some(row.provider_name()), Some(row.provider_id())]);
        Self {
            identity: owners.map(|owners| Box::new(CatalogIdentity { owners, favorites: favorite_now, recents })),
            connected,
            favorites: favorite_options,
            recents: recent_options,
            rows,
            targets,
            providers,
            known_variants: OnceCell::new(),
            picked: RefCell::default(),
            current: local.current(),
            expanded: Rc::default(),
            muted: Color::TRANSPARENT,
            marker,
        }
    }

    /// The indexes of the rows matching `needle`. `options` ranks them once after variant filtering.
    /// A search with `/` matches a model in either reading: the whole
    /// search against its ID, which may hold a slash itself (`x-ai/grok-4.7` on OpenRouter), or the provider's name or
    /// ID before the first `/` and the model's title or ID after it, where an empty side matches every row.
    fn search(&self, needle: &str) -> Vec<usize> {
        let go = |search: &str, score: &dyn Fn(&[f64; 4], f64, usize) -> f64| {
            fuzzy::matching_prepared(search, &self.targets, score)
        };
        match needle.split_once('/') {
            None => go(needle, &|_, total, _| total),
            Some((provider, model)) => {
                let mut found = go(needle, &|keys, _, _| keys[2]);
                let providers = |name| fuzzy::matching_prepared(name, &self.providers, |_, score, _| score);
                match (provider.trim(), model.trim()) {
                    ("", "") => found.extend(0..self.rows.len()),
                    (provider, "") => found.extend(providers(provider)),
                    ("", model) => found.extend(go(model, &|keys, _, _| keys[0].max(keys[2]))),
                    (provider, model) => {
                        let of_provider: HashSet<_> = providers(provider).into_iter().collect();
                        found.extend(go(model, &|keys, _, index| {
                            if of_provider.contains(&index) { keys[0].max(keys[2]) } else { 0.0 }
                        }));
                    }
                }
                found.sort_unstable();
                found.dedup();
                found
            }
        }
    }

    /// A search of several words where one names a variant of the models the others find: those
    /// models, the variant, and the other words.
    fn variant_search(&self, needle: &str) -> Option<(Vec<usize>, String, String)> {
        let words: Vec<&str> = needle.split_whitespace().collect();
        if words.len() < 2 {
            return None;
        }
        let known = self.known_variants.get_or_init(|| known_variants(&self.rows));
        let word_bytes: usize = words.iter().map(|word| word.len()).sum();
        let separators = words.len() - 2;
        let mut rest = String::new();
        let mut key = String::new();
        for (at, word) in words.iter().enumerate() {
            // There can be no acceptable search result if no displayed model offers this variant.
            if !known.contains(variant_key(word, &mut key)) {
                continue;
            }
            rest.clear();
            rest.reserve_exact(word_bytes - word.len() + separators);
            for (other, word) in words.iter().enumerate() {
                if other != at {
                    if !rest.is_empty() {
                        rest.push(' ');
                    }
                    rest.push_str(word);
                }
            }
            let found: Vec<usize> = self
                .search(&rest)
                .into_iter()
                .filter(|&index| self.rows[index].variants.iter().any(|variant| variant.eq_ignore_ascii_case(word)))
                .collect();
            if !found.is_empty() {
                return Some((found, word.to_lowercase(), rest));
            }
        }
        None
    }

    fn picked_variant(&self, value: &Model) -> Option<String> {
        let picked = self.picked.borrow();
        let (rows, variant) = picked.as_ref()?;
        rows.iter()
            .map(|&index| &self.rows[index])
            .filter(|row| row.value == *value)
            .find_map(|row| row.variants.iter().find(|id| id.eq_ignore_ascii_case(variant)))
            .cloned()
    }

    fn options(&self, query: &str) -> Vec<SelectOption<Model>> {
        drop(self.picked.take());
        let needle = query.trim();
        if !needle.is_empty() {
            let (mut matches, variant, needle) = match self.variant_search(needle) {
                Some((found, variant, rest)) => (found, Some(variant), rest),
                None => (self.search(needle), None, needle.to_owned()),
            };
            let needle = needle.as_str();
            let search = needle.split_once('/').map_or(needle, |(_, model)| model.trim()).to_lowercase();
            let compact_search = OnceCell::new();
            let mut compact_title = String::new();
            matches.sort_by_cached_key(|&index| {
                let row = &self.rows[index];
                (tier(row, &search, &compact_search, &mut compact_title), !row.priority, row.recent, index)
            });
            let options = matches
                .iter()
                .map(|&index| {
                    let row = &self.rows[index];
                    // Search results name the provider inline. Without a category, the trailing slot keeps the
                    // favorite marker instead of falling back to the provider name.
                    let mut option = SelectOption::new(row.title.clone(), row.value.clone());
                    option.description = Some(row.provider_name.clone());
                    marked(&mut option, row.favorite, self.marker);
                    with_facts(&mut option, row);
                    option
                })
                .collect();
            if let Some(variant) = variant {
                drop(self.picked.replace(Some((matches.into_boxed_slice(), variant))));
            }
            return options;
        }
        let whitespace = !query.is_empty();
        let option = |row: &Row| {
            let mut option = SelectOption::new(row.title.clone(), row.value.clone());
            option.category = row.category().map(str::to_owned);
            if whitespace {
                option.search_description = Some(row.provider_name.clone());
                option.search_footer = Some(if row.favorite { "*".to_owned() } else { String::new() });
            }
            marked(&mut option, row.favorite, self.marker);
            with_facts(&mut option, row);
            option
        };
        if !self.connected {
            let mut options = Vec::with_capacity(self.rows.len());
            options.extend(
                self.rows
                    .iter()
                    .filter(|row| row.priority)
                    .chain(self.rows.iter().filter(|row| !row.priority))
                    .map(option),
            );
            return options;
        }
        // A model under Favorites or Recent stays in its provider group too.
        let free = |row: &&Row| row.category() == Some("Free");
        let mut options = self.favorites.iter().chain(&self.recents).cloned().collect();
        self.append_collapsed(&mut options, self.rows.iter().filter(|row| !free(row)), &option);
        self.append_collapsed(&mut options, self.rows.iter().filter(free), &option);
        options.shrink_to_fit();
        options
    }
}

impl Catalog {
    /// Shares `expanded` across the catalogs of one dialog, and draws a collapsed row in `muted`.
    fn expanding(mut self, expanded: Rc<RefCell<HashSet<String>>>, muted: Color) -> Self {
        self.expanded = expanded;
        self.muted = muted;
        self
    }

    /// Each group shows the newest version of a model and one muted `+N more` row at its end for the
    /// rest, until Enter on that row expands the group. The current, favorite and recent models always show.
    fn append_collapsed<'a>(
        &self,
        options: &mut Vec<SelectOption<Model>>,
        rows: impl Iterator<Item = &'a Row>,
        option: &impl Fn(&Row) -> SelectOption<Model>,
    ) {
        let mut newest = HashSet::new();
        let mut hidden = 0;
        let mut rows = rows.peekable();
        while let Some(row) = rows.next() {
            let category = row.category().unwrap_or_default();
            let kept = row.favorite
                || row.recent != usize::MAX
                || self.current.as_ref() == Some(&row.value)
                || self.expanded.borrow().contains(category);
            // Rows are newest first, so the first of a version group is its newest.
            let first = row.version.as_ref().is_none_or(|version| newest.insert((row.provider_id(), version)));
            if kept || first {
                options.push(option(row));
            } else {
                hidden += 1;
            }
            if hidden > 0 && rows.peek().is_none_or(|next| next.category() != row.category()) {
                let title = format!("+{hidden} more");
                let mut older = SelectOption::new(title.clone(), Model::new(category, ""));
                older.category = row.category().map(str::to_owned);
                older.title_spans = Some(vec![(title, Some(self.muted))]);
                options.push(older);
                hidden = 0;
            }
        }
    }
}

/// Merge facts into pinned options once per catalog, retaining the first visible row for each model.
fn populate_pinned_facts(rows: &[Row], favorites: &mut [SelectOption<Model>], recents: &mut [SelectOption<Model>]) {
    let mut pinned: HashMap<&Model, Option<&Row>> =
        favorites.iter().chain(recents.iter()).map(|option| (&option.value, None)).collect();
    let mut remaining = pinned.len();
    for row in rows {
        if remaining == 0 {
            break;
        }
        if let Some(slot) = pinned.get_mut(&row.value).filter(|slot| slot.is_none()) {
            *slot = Some(row);
            remaining -= 1;
        }
    }
    // Move out the row references before mutating the options whose model IDs the map borrows.
    let facts: Vec<_> = favorites.iter().chain(recents.iter()).map(|option| pinned[&option.value]).collect();
    for (option, row) in favorites.iter_mut().chain(recents.iter_mut()).zip(facts) {
        if let Some(row) = row {
            with_facts(option, row);
        }
    }
}

/// The row's facts show under the list while it is highlighted.
fn with_facts(option: &mut SelectOption<Model>, row: &Row) {
    option.detail = Some(select::Detail::Text(row.facts.clone()));
}

/// `title` without its version numbers, so that `GPT-6.2 Sol` and `GPT-6.1 Sol` read the same while `gpt-oss-20b` and
/// `gpt-oss-120b` do not: a number goes unless a letter or digit follows it.
fn unversioned(title: &str) -> String {
    let lower = title.to_lowercase();
    let mut chars = lower.char_indices().peekable();
    let mut name = String::new();
    let mut separator = false;
    let mut emit = |ch: char| {
        if ch.is_alphanumeric() {
            if separator && !name.is_empty() {
                name.push(' ');
            }
            separator = false;
            name.push(ch);
        } else {
            separator = true;
        }
    };
    while let Some((start, ch)) = chars.next() {
        if !ch.is_ascii_digit() {
            emit(ch);
            continue;
        }
        let mut end = start + 1;
        while let Some(&(at, next)) = chars.peek() {
            if !next.is_ascii_digit() && !(next == '.' && lower.as_bytes().get(at + 1).is_some_and(u8::is_ascii_digit))
            {
                break;
            }
            chars.next();
            end = at + 1;
        }
        if chars.peek().is_some_and(|(_, next)| next.is_alphanumeric()) {
            lower[start..end].chars().for_each(&mut emit);
        }
    }
    name
}

/// The line of facts shown under the list for the highlighted model, each only when the model has it: the context window, the price in dollars per million input and output tokens (or `Free`),
/// the release month, and `beta` or `alpha` from the status.
fn facts(model: &ModelInfo) -> String {
    let context = (model.limit.context > 0).then(|| format!("{} context", tokens(model.limit.context)));
    let price = match model.cost.first() {
        _ if is_free(model) => Some("Free".to_owned()),
        Some(cost) => Some(format!("${}/${} per 1M tokens", dollars(cost.input), dollars(cost.output))),
        None => None,
    };
    // Release dates are days, so the month is read in UTC.
    let released = model.time.released as i64;
    let month = (released > 0).then(|| {
        let date = opencode_util::time::Date::from_days(released.div_euclid(86_400_000));
        format!("{} {}", opencode_util::time::MONTHS[date.month as usize - 1], date.year)
    });
    let tag = match model.status {
        ModelInfoStatus::Beta => Some("beta".to_owned()),
        ModelInfoStatus::Alpha => Some("alpha".to_owned()),
        _ => None,
    };
    [context, price, month, tag].into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

/// Marks a favorite in the trailing slot, which only marks favorites.
fn marked(option: &mut SelectOption<Model>, favorite: bool, marker: Color) {
    if favorite {
        option.footer = Some("*".to_owned());
        option.footer_fg = Some(marker);
    }
}

/// `ModelDetail`: the selected model's price (unless `price` is false), input modalities, context window, and
/// reasoning support, below the list. Only the free models picker shows it.
pub fn detail(model: &ModelInfo, price: bool) -> select::Detail {
    let model = model.clone();
    select::Detail::View(Rc::new(move |cx| {
        let (app, theme) = (&cx.app, &cx.theme);
        let cost = if is_free(&model) {
            "Free".to_owned()
        } else {
            model
                .cost
                .first()
                .map_or(String::new(), |cost| format!("${}/${}", dollars(cost.input), dollars(cost.output)))
        };
        let mut facts: Vec<String> = vec![
            model.capabilities.input.iter().map(|value| modality(value)).collect::<Vec<_>>().join(", "),
            tokens(model.limit.context),
        ];
        if !model.variants.is_empty() {
            facts.push("Reasoning".to_owned());
        }
        let list = |items: Vec<String>| {
            let spans: Vec<Span> = items
                .into_iter()
                .filter(|item| !item.is_empty())
                .enumerate()
                .flat_map(|(index, item)| {
                    let separator = (index > 0).then(|| " · ".fg(theme.neutral().step(400)));
                    separator.into_iter().chain([item.fg(theme.text.muted)])
                })
                .collect();
            Text::new(app, spans).wrap(WrapMode::None).shrink(0.0)
        };
        let row = View::new(app).row().gap(2).justify(Justify::SpaceBetween);
        if price {
            row.add(&Text::new(app, cost.as_str()).fg(theme.text.muted).wrap(WrapMode::None));
        } else {
            row.justify(Justify::Start);
        }
        row.add(&list(facts));
        row.as_any()
    }))
}

fn dollars(value: f64) -> String {
    format!("{}", (value * 100.0).round() / 100.0)
}

fn modality(value: &str) -> String {
    if value == "pdf" {
        return "PDF".to_owned();
    }
    let mut chars = value.chars();
    chars.next().map_or(String::new(), |first| first.to_uppercase().chain(chars).collect())
}

fn tokens(value: i64) -> String {
    if value >= 1_000_000 {
        return format!("{}M", (value as f64 / 100_000.0).round() / 10.0);
    }
    if value >= 1_000 {
        return format!("{}K", (value as f64 / 1_000.0).round());
    }
    value.to_string()
}

/// Models to select right after a sign-in instead of opening the picker; the same table as the TypeScript clients.
const SIGN_IN_DEFAULTS: &[(&str, &str, &str)] = &[("google-ai-plan", "gemini-4-hydrogen", "high")];

/// `openAfterSignIn`: selects the provider's recommended model, or lists the models the integration just connected.
pub fn show_after_sign_in(local: &Rc<Local>, integration: Option<String>) {
    let preset = integration.as_deref().and_then(|id| SIGN_IN_DEFAULTS.iter().find(|(provider, ..)| *provider == id));
    let Some(&(provider, model_id, variant)) = preset else { return show(local, integration) };
    let model = Model::new(provider, model_id);
    let Some(info) = local.model_info(&model) else { return show(local, integration) };
    local.set(&model, true);
    if info.variants.iter().any(|item| item.id == variant) {
        local.set_variant(Some(variant));
    }
    local.dialogs.clear();
}

/// `DialogModel`'s `select`: selects the model, then offers its variants unless the current one still applies.
pub fn choose(local: &Rc<Local>, model: &Model) {
    local.set(model, true);
    if local.needs_variant_picker() {
        crate::dialogs::variant::show(local);
    } else {
        local.dialogs.clear();
    }
}

/// Selects `model` and `variant` in one step, without the variant dialog.
fn choose_variant(local: &Rc<Local>, model: &Model, variant: &str) {
    local.set(model, true);
    local.set_variant(Some(variant));
    local.dialogs.clear();
}

pub fn connect(local: &Rc<Local>) {
    crate::dialogs::integration::show(local, Some(crate::dialogs::integration::show_models()));
}

pub fn install(tui: &Rc<Tui>) {
    let local = tui.local.clone();
    let command = |id: &str, run: fn(&Rc<Local>)| {
        TuiCommand::new(id, bind!(local, |local, _, _| run(&local))).bind(Bind::Off).group("Agent")
    };
    let slash = |name: &str, aliases: &[&str]| Slash::new(name).aliases(aliases.iter().copied());
    let commands = vec![
        command("model.list", |local| show(local, None))
            .title("Switch model")
            .palette()
            .suggested(opentui::keymap::Condition::Always)
            .slash(slash("models", &["model"])),
        command("model.cycle_recent", |local| local.cycle(1)).title("Model cycle"),
        command("model.cycle_recent_reverse", |local| local.cycle(-1)).title("Model cycle reverse"),
        command("model.cycle_favorite", |local| local.cycle_favorite(1)).title("Favorite cycle"),
        command("model.cycle_favorite_reverse", |local| local.cycle_favorite(-1)).title("Favorite cycle reverse"),
        command("agent.list", crate::dialogs::agent::show).title("Switch agent").palette().slash(slash("agents", &[])),
        command("usage.show", crate::dialogs::usage::show).title("View usage").palette().slash(slash("usage", &[])),
        command("agent.cycle", |local| local.move_agent(1)).title("Agent cycle"),
        command("variant.cycle", |local| local.cycle_variant())
            .title("Следующий уровень рассуждений")
            .palette_when(opentui::keymap::Condition::when(bind!(local, |local| local.has_variants()))),
        command("variant.list", |local| {
            if !local.has_variants() {
                local.toasts.show(
                    ToastOptions::new(Variant::Info, "У этой модели нет доступных уровней рассуждений.")
                        .title("Глубина рассуждений недоступна"),
                );
                return;
            }
            crate::dialogs::variant::show(local);
        })
        .title("Глубина рассуждений")
        .palette_when(opentui::keymap::Condition::when(bind!(local, |local| local.has_variants())))
        .slash(slash("effort", &["thinking", "variants"])),
        command("agent.cycle.reverse", |local| local.move_agent(-1)).title("Agent cycle reverse"),
    ];
    let names: Vec<String> = commands.iter().filter_map(|command| command.id.clone()).collect();
    let layers = [KeymapLayer::global(commands), KeymapLayer::default().bindings(names)];
    for layer in layers {
        match tui.keymap.layer(layer) {
            Ok(disposer) => local.layers.borrow_mut().push(disposer),
            Err(error) => log::error!("model keymap layer: {error}"),
        }
    }
    local.load();
}

/// Apply startup agent and model choices when their catalogs and saved preferences are available.
pub fn startup(local: &Rc<Local>, agent: Option<String>, model: Option<Model>) {
    if agent.is_none() && model.is_none() {
        return;
    }
    local.startup_agent.replace(agent.clone());
    local.startup_model.replace(model.clone());
    let pending = Rc::new(RefCell::new(Some((agent, model))));
    let listener: Rc<RefCell<Option<Disposer>>> = Rc::default();
    let apply = {
        let pending = pending.clone();
        let listener = listener.clone();
        bind!(local, |local| {
            if !local.ready() || !local.catalog_ready() || local.agents().is_empty() {
                return;
            }
            let Some((agent, model)) = pending.borrow_mut().take() else { return };
            drop(listener.borrow_mut().take());
            if let Some(agent) = agent {
                local.set_agent(&agent);
            }
            // A session opened at startup keeps its own model; the flag still updates recents.
            match model {
                Some(model) if local.route().is_some() => local.add_recent_valid(&model),
                Some(model) => local.set(&model, true),
                None => {}
            }
        })
    };
    *listener.borrow_mut() = Some(local.subscribe(apply.clone()));
    apply();
}

/// Legacy alert hook. The inline limit label remains independent of OpenCode usage toasts.
pub fn usage_alerts(_local: &Local) {}

/// The agent and model the prompt shows and submits: what the user chose here (`useLocal`), once this
/// state has its catalog.
pub fn prompt_selection(tui: &Tui) -> Option<crate::prompt::metadata::Selection> {
    let local = &tui.local;
    let agent = local.agent().filter(|_| local.catalog_ready())?;
    let model = prompt_model(local);
    Some(crate::prompt::metadata::Selection { agent, model })
}

/// Internal prompt rendering and submission only use the selected agent's ID.
/// Preserve the full public selection for callers that need its configuration.
pub(crate) struct PromptSelectionId {
    pub(crate) agent: AgentID,
    pub(crate) model: Option<crate::prompt::metadata::Choice>,
}

pub(crate) fn prompt_selection_id(tui: &Tui) -> Option<PromptSelectionId> {
    let local = &tui.local;
    let agent = AgentID(local.agent_id().filter(|_| local.catalog_ready())?);
    Some(PromptSelectionId { agent, model: prompt_model(local) })
}

fn prompt_model(local: &Local) -> Option<crate::prompt::metadata::Choice> {
    local.selection().map(|selection| crate::prompt::metadata::Choice {
        provider_id: selection.model.provider_id,
        model_id: selection.model.model_id,
        variant: selection.variant,
    })
}
