//! Model picker for users without a connected provider.

use std::collections::{HashMap, HashSet};

use opencode_api::generated::{ModelInfo, ModelInfoStatus};
use opencode_local::model_pref::Model;
use opencode_ui::fuzzy;
use opencode_ui::select::{ActionRun, SelectAction};

use crate::dialogs::model::{self, is_free};
use crate::local::Local;
use crate::prelude::*;

pub fn show(local: &Rc<Local>) {
    let weak = Rc::downgrade(local);
    local.dialogs.replace(
        bind!(weak, |local, cx| {
            // Favoriting does not reorder the list until the dialog is reopened.
            let order = PreferenceOrder::new(&local.favorite(), &local.recent());
            let marker = cx.theme.text.formfield.selected;
            let options: select::Options<Model> =
                Rc::new(bind!(local, |local, query: &str| options(&local, query, &order, marker)));
            let mut props = SelectProps::dynamic("Free models", options.clone());
            props.description = Some("Connect a provider for access to more models".to_owned());
            props.flat = true;
            props.skip_filter = true;
            props.current = local.current();
            props.on_select =
                Some(Rc::new(bind!(local, |local, option: &SelectOption<Model>| model::choose(&local, &option.value))));
            let connect = Rc::new(bind!(local, |local| model::connect(&local)));
            let favorite_title = bind!(local, |local, option: Option<&SelectOption<Model>>| {
                let favorite = option.is_some_and(|option| local.is_favorite(&option.value));
                String::from(if favorite { "unfavorite" } else { "favorite" })
            }, else String::from("favorite"));
            props.actions = vec![
                SelectAction {
                    run: ActionRun::Dialog(connect),
                    ..SelectAction::new("model.dialog.provider", "connect provider", |_| {})
                },
                SelectAction {
                    title: Rc::new(favorite_title),
                    ..SelectAction::new("model.dialog.favorite", "favorite", {
                        bind!(local, |local, option| local.toggle_favorite(&option.value))
                    })
                },
            ];
            let (view, handle) = select::select(cx, props);
            cx.on_close(local.subscribe(move || handle.set_options(options(&handle.filter()))));
            view
        }, else View::new(&cx.app)),
        None,
        DialogOptions::default(),
    );
}

fn options(local: &Local, query: &str, order: &PreferenceOrder, marker: Color) -> Vec<SelectOption<Model>> {
    let Some(models) = local.model_snapshot() else { return Vec::new() };
    let favorite_now: HashSet<_> = local.favorite().into_iter().collect();
    // Score the accepted model list before building expensive view details.
    let mut all: Vec<_> =
        models.iter().filter(|model| !matches!(model.status, ModelInfoStatus::Deprecated) && is_free(model)).collect();
    let option = |model: &ModelInfo| {
        let value = Model::new(&model.provider_id.0, &model.id);
        let favorite = favorite_now.contains(&value);
        let mut option = SelectOption::new(model.name.clone(), value);
        if favorite {
            option.footer = Some("*".to_owned());
            option.footer_fg = Some(marker);
        }
        option.detail = Some(model::detail(model, false));
        option
    };
    let mut key = String::new();
    let needle = query.trim();
    if !needle.is_empty() {
        let scores = vec![std::cell::Cell::new(0.0); all.len()];
        let record = |keys: &[f64; 1], _: f64, index: usize| {
            scores[index].set(keys[0]);
            keys[0]
        };
        let mut matches = fuzzy::go_scored(needle, &all, |model| [Some(model.name.as_str())], record, 0.0, usize::MAX);
        // fuzzysort returns equal scores in heap order; keep the server's order, which is newest first.
        matches.sort_by(|&a, &b| scores[b].get().total_cmp(&scores[a].get()).then(a.cmp(&b)));
        matches.sort_by_cached_key(|&index| {
            let model = all[index];
            !order.favorites.contains(model_key(&mut key, &model.provider_id.0, &model.id))
        });
        return matches.into_iter().map(|index| option(all[index])).collect();
    }
    // Favorites first, then most recently used, then the server's order.
    all.sort_by_cached_key(|model| {
        let key = model_key(&mut key, &model.provider_id.0, &model.id);
        (!order.favorites.contains(key), order.recent.get(key).copied().unwrap_or(usize::MAX))
    });
    all.into_iter().map(option).collect()
}

/// The preference snapshot controls order until the picker closes; stars still use live preferences.
struct PreferenceOrder {
    favorites: HashSet<String>,
    recent: HashMap<String, usize>,
}

impl PreferenceOrder {
    fn new(favorites: &[Model], recent: &[Model]) -> Self {
        let favorites = favorites.iter().map(Model::key).collect();
        let mut ranks = HashMap::with_capacity(recent.len());
        for (index, model) in recent.iter().enumerate() {
            ranks.entry(model.key()).or_insert(index);
        }
        Self { favorites, recent: ranks }
    }
}

/// Match `Model::key` without allocating an owned key for every catalog row.
fn model_key<'a>(scratch: &'a mut String, provider: &str, id: &str) -> &'a str {
    scratch.clear();
    scratch.push_str(provider);
    scratch.push('/');
    scratch.push_str(id);
    scratch
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preference_order_uses_first_recent_occurrence_and_full_model_key() {
        let first = Model::new("provider", "group/модель");
        let second = Model::new("provider", "other");
        let order = PreferenceOrder::new(&[first.clone()], &[first.clone(), second.clone(), first.clone()]);
        let mut scratch = String::new();
        let key = model_key(&mut scratch, &first.provider_id, &first.model_id);
        assert_eq!(key, first.key());
        assert!(order.favorites.contains(key));
        assert_eq!(order.recent.get(key), Some(&0));
        let key = model_key(&mut scratch, &second.provider_id, &second.model_id);
        assert!(!order.favorites.contains(key));
        assert_eq!(order.recent.get(key), Some(&1));
    }
}
