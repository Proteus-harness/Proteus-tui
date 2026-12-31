//! Workspace usage limits and account status.

use opencode_api::generated::{
    ModelInfo, ProviderInfo, UsageLimitsBudget, UsageLimitsBudgetCoverage, UsageLimitsBudgetPer,
    UsageLimitsBudgetScope, UsageLimitsInfo,
};
use opencode_api::js::locale_compare;
use opencode_ui::dialog::{DIALOG_LIST_INSET, DialogCx, layout};
use opencode_ui::select::Select;
use opencode_util::time::{self, Zone};
use std::collections::HashSet;

use crate::local::Local;
use crate::prelude::*;

/// One limit on a model (`ModelLimit`).
#[derive(Clone, Debug, PartialEq)]
pub struct ModelLimit {
    pub budget: UsageLimitsBudget,
    pub spent: f64,
    pub left: f64,
}

/// What a model has left (`ModelUsage`): the limit closest to running out sets it.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelUsage {
    pub left: f64,
    pub reached: bool,
    pub resets_at: f64,
    /// Every limit on the model, the one that sets `left` first.
    pub limits: Vec<ModelLimit>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Plenty,
    Low,
    Out,
    Reached,
}

pub fn served_by_console(provider: Option<&ProviderInfo>) -> bool {
    provider.is_some_and(|provider| {
        provider.integration_id.as_ref().is_some_and(|id| id.0 == "opencode") && provider.id.0 != "opencode-go"
    })
}

struct MatchedLimit<'a> {
    budget: &'a UsageLimitsBudget,
    spent: f64,
    left: f64,
}

/// One budget matcher for compact overview rows and the explicit model detail.
fn matching_limits<'a>(
    info: &'a UsageLimitsInfo,
    model: &'a ModelInfo,
    provider: Option<&'a ProviderInfo>,
) -> impl Iterator<Item = MatchedLimit<'a>> {
    let budgets: &[_] = if crate::dialogs::model::is_free(model) { &[] } else { &info.budgets };
    let limit = |budget: &'a UsageLimitsBudget, spent: f64| MatchedLimit {
        budget,
        spent,
        left: (budget.limit - spent).max(0.0),
    };
    budgets.iter().filter_map(move |budget| {
        if matches!(budget.coverage, UsageLimitsBudgetCoverage::All) {
            return served_by_console(provider).then(|| limit(budget, budget.spent));
        }
        let entry =
            budget.models.iter().find(|item| item.provider_id.0 == model.provider_id.0 && item.model_id == model.id)?;
        let spent =
            if matches!(budget.per, UsageLimitsBudgetPer::Model) { entry.spent.unwrap_or(0.0) } else { budget.spent };
        Some(limit(budget, spent))
    })
}

#[derive(Clone, Copy)]
struct Summary {
    left: f64,
    reached: bool,
    resets_at: f64,
}

impl Summary {
    fn of(budget: &UsageLimitsBudget, spent: f64) -> Self {
        Self {
            left: (budget.limit - spent).max(0.0),
            reached: spent >= budget.limit,
            resets_at: f64::INFINITY.min(budget.resets_at),
        }
    }

    fn merge(self, other: Self) -> Self {
        Self {
            left: if other.left.total_cmp(&self.left).is_lt() { other.left } else { self.left },
            reached: self.reached || other.reached,
            resets_at: self.resets_at.min(other.resets_at),
        }
    }
}

#[derive(Default)]
struct CatalogUsage<'a> {
    all: Option<Summary>,
    by_model: HashMap<(&'a str, &'a str), Summary>,
}

impl<'a> CatalogUsage<'a> {
    fn new(info: &'a UsageLimitsInfo) -> Self {
        let mut catalog = Self::default();
        let mut seen = HashSet::new();
        for budget in &info.budgets {
            if matches!(budget.coverage, UsageLimitsBudgetCoverage::All) {
                let summary = Summary::of(budget, budget.spent);
                catalog.all = Some(catalog.all.map_or(summary, |previous| previous.merge(summary)));
                continue;
            }
            // The detailed matcher uses only the first entry for a model in each budget.
            seen.clear();
            for item in &budget.models {
                let key = (item.provider_id.0.as_str(), item.model_id.as_str());
                if seen.insert(key) {
                    let spent = if matches!(budget.per, UsageLimitsBudgetPer::Model) {
                        item.spent.unwrap_or(0.0)
                    } else {
                        budget.spent
                    };
                    let summary = Summary::of(budget, spent);
                    catalog.by_model.entry(key).and_modify(|old| *old = old.merge(summary)).or_insert(summary);
                }
            }
        }
        catalog
    }

    fn get(&self, model: &ModelInfo, provider: Option<&ProviderInfo>) -> Option<Summary> {
        if crate::dialogs::model::is_free(model) {
            return None;
        }
        let own = self.by_model.get(&(model.provider_id.0.as_str(), model.id.as_str())).copied();
        match (own, if served_by_console(provider) { self.all } else { None }) {
            (Some(own), Some(all)) => Some(own.merge(all)),
            (own, all) => own.or(all),
        }
    }
}

pub fn model_usage(info: &UsageLimitsInfo, model: &ModelInfo, provider: Option<&ProviderInfo>) -> Option<ModelUsage> {
    let mut limits: Vec<_> = matching_limits(info, model, provider)
        .map(|item| ModelLimit { budget: item.budget.clone(), spent: item.spent, left: item.left })
        .collect();
    limits.sort_by(|a, b| a.left.total_cmp(&b.left));
    let binding = limits.first()?;
    Some(ModelUsage {
        left: binding.left,
        reached: limits.iter().any(|item| item.spent >= item.budget.limit),
        resets_at: limits.iter().map(|item| item.budget.resets_at).fold(f64::INFINITY, f64::min),
        limits,
    })
}

fn model_summary(
    info: &UsageLimitsInfo,
    model: &ModelInfo,
    provider: Option<&ProviderInfo>,
) -> Option<Summary> {
    matching_limits(info, model, provider)
        .map(|item| Summary::of(item.budget, item.spent))
        .reduce(Summary::merge)
}

/// Sidebar uses a compact amount/color, not the owned list of covered models.
pub(crate) fn sidebar_limit_label(
    info: &UsageLimitsInfo,
    model: &ModelInfo,
    provider: Option<&ProviderInfo>,
) -> Option<(String, bool)> {
    let usage = model_summary(info, model, provider)?;
    Some((
        format_dollars(usage.left),
        matches!(usage_level(usage.left, usage.reached, model), Level::Out | Level::Reached),
    ))
}

/// The prompt uses just the tightest balance and whether any matching limit
/// is reached. Borrow the budget's covered-model list instead of cloning it.
pub(crate) fn prompt_limit_label(
    info: &UsageLimitsInfo,
    model: &ModelInfo,
    provider: Option<&ProviderInfo>,
) -> Option<(String, bool)> {
    let usage = model_summary(info, model, provider)?;
    match usage_level(usage.left, usage.reached, model) {
        Level::Plenty => None,
        Level::Reached => Some(("Limit reached".to_owned(), true)),
        level => Some((format!("{} left", format_dollars(usage.left)), level == Level::Out)),
    }
}

pub fn level(usage: &ModelUsage, model: &ModelInfo) -> Level {
    usage_level(usage.left, usage.reached, model)
}

fn usage_level(left: f64, reached: bool, model: &ModelInfo) -> Level {
    if reached || left <= 0.0 {
        return Level::Reached;
    }
    let request = model.limit.context as f64 / 1_000_000.0 * model.cost.first().map_or(0.0, |cost| cost.input);
    if left < request {
        return Level::Out;
    }
    if left < request * 3.0 {
        return Level::Low;
    }
    Level::Plenty
}

/// `formatDollars`: whole amounts without cents, and a sliver as `<$0.01`.
pub fn format_dollars(value: f64) -> String {
    if value > 0.0 && value < 0.01 {
        return "<$0.01".into();
    }
    let negative = value < 0.0;
    let text = if value.fract() == 0.0 { format!("{:.0}", value.abs()) } else { format!("{:.2}", value.abs()) };
    let (whole, cents) = text.split_once('.').map_or((text.as_str(), None), |(w, c)| (w, Some(c)));
    let mut grouped = String::new();
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    let sign = if negative { "-" } else { "" };
    match cents {
        Some(cents) => format!("{sign}${grouped}.{cents}"),
        None => format!("{sign}${grouped}"),
    }
}

/// `formatReset`: the time today, else the day with the time unless it is midnight here.
pub fn format_reset(at: f64) -> String {
    format_reset_at(at, time::now_ms())
}

fn format_reset_at(at: f64, now: i64) -> String {
    let Some(date) = Zone::Local.at(at as i64) else { return "Invalid Date".into() };
    let time = date.short_time();
    if Zone::Local.at(now).is_some_and(|now| now.date == date.date) {
        return format!("{time} today");
    }
    let day = date.month_day();
    if date.hour == 0 && date.minute == 0 {
        return day;
    }
    format!("{day}, {time}")
}

/// `limitScope`: who spends from a limit, and which models it pools.
pub fn limit_scope(budget: &UsageLimitsBudget, workspace: Option<&str>) -> String {
    let who = if matches!(budget.scope, UsageLimitsBudgetScope::Each) {
        "Only you".to_owned()
    } else if budget.shared {
        format!("Everyone in {}", workspace.unwrap_or("the workspace"))
    } else {
        "You and others".to_owned()
    };
    if matches!(budget.per, UsageLimitsBudgetPer::Model) {
        return who;
    }
    format!("{who} · {}", limit_models(budget))
}

fn limit_models(budget: &UsageLimitsBudget) -> String {
    if matches!(budget.coverage, UsageLimitsBudgetCoverage::All) {
        return "All models".into();
    }
    let vendors = (!budget.vendors.is_empty()).then(|| list(&budget.vendors));
    let price = budget.input_price_at_least.map(|price| format!("{} per 1M", format_dollars(price)));
    match (vendors, price) {
        (Some(vendors), Some(price)) => format!("{vendors} models over {price}"),
        (Some(vendors), None) => format!("All {vendors} models"),
        (None, Some(price)) => format!("Models over {price}"),
        (None, None) => {
            let names: Vec<&str> = budget.models.iter().take(3).map(|model| model.name.as_str()).collect();
            if budget.models.len() > 3 {
                return format!("{} +{} more", names.join(", "), budget.models.len() - 3);
            }
            names.join(", ")
        }
    }
}

fn list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [a, b] => format!("{a} and {b}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

impl Local {
    pub fn model_usage(&self, model: &ModelInfo) -> Option<ModelUsage> {
        self.with_usage_catalog(|state, providers, _| {
            let info = state??;
            let provider = providers.iter().find(|provider| provider.id == model.provider_id);
            model_usage(info, model, provider)
        })
    }
}

pub fn show(local: &Rc<Local>) {
    local.load_usage(true);
    local.dialogs.replace(
        bind!(local, |local, cx| {
            build(cx, &local)
        }, else View::new(&cx.app)),
        None,
        DialogOptions::default(),
    );
}

struct Row {
    model: ModelInfo,
    usage: Summary,
    level: Level,
}

fn key(model: &ModelInfo) -> String {
    format!("{}/{}", model.provider_id.0, model.id)
}

fn rows(local: &Local) -> Vec<Row> {
    // The limits and providers are read once for the catalog, not copied for each model.
    let mut rows: Vec<Row> = local.with_usage_catalog(|state, providers, models| {
        let Some(Some(info)) = state else { return Vec::new() };
        let catalog = CatalogUsage::new(info);
        let mut by_id = HashMap::with_capacity(providers.len());
        for provider in providers {
            by_id.entry(provider.id.0.as_str()).or_insert(provider);
        }
        models
            .iter()
            .filter_map(|model| {
                let provider = by_id.get(model.provider_id.0.as_str()).copied();
                let usage = catalog.get(model, provider)?;
                let level = usage_level(usage.left, usage.reached, model);
                Some(Row { model: model.clone(), usage, level })
            })
            .collect()
    });
    rows.sort_by(|a, b| locale_compare(&a.model.name, &b.model.name));
    rows
}

fn build(cx: &Rc<DialogCx>, local: &Rc<Local>) -> View {
    let error = cx.theme.text.feedback.error.base;
    let state =
        local.with_usage(|state| state.map(|info| info.map(|info| (info.workspace.name.clone(), info.go.is_some()))));
    // Reopen on a state change because signed-out, loading, and ready states use different layouts, and the header
    // reads differently with a Go allowance.
    let layout = |local: &Local| local.with_usage(|state| state.map(|info| info.map(|info| info.go.is_some())));
    let shown = layout(local);
    let weak = Rc::downgrade(local);
    let reopened = Rc::new(Cell::new(false));
    let handle: Rc<RefCell<Option<Select<String>>>> = Rc::default();
    let refresh = handle.clone();
    let active: Rc<RefCell<Option<String>>> = Rc::default();
    let selected = active.clone();
    // The rows change with the catalog and the limits, not with the selection, so a move only redraws their footers.
    let listed = Rc::new(RefCell::new(rows(local)));
    let relisted = listed.clone();
    cx.on_close(local.subscribe(bind!(weak, |local| {
        if reopened.get() {
            return;
        }
        if layout(&local) != shown {
            reopened.set(true);
            let again = local.clone();
            local.app.defer(move |_| show(&again));
            return;
        }
        *relisted.borrow_mut() = rows(&local);
        if let Some(handle) = refresh.borrow().as_ref() {
            handle.set_options(options(&local, &relisted.borrow(), &selected.borrow(), error));
        }
    })));
    let Some(info) = state else { return message(cx, "Usage", "Loading…", false) };
    let Some((workspace, go)) = info else {
        return message(
            cx,
            "Usage",
            "Sign in to OpenCode Console with /connect to see your workspace's usage limits.",
            true,
        );
    };
    let resets = listed.borrow().iter().map(|row| row.usage.resets_at).fold(f64::INFINITY, f64::min);
    let description = [
        workspace.as_ref().map(|name| format!("Workspace: {name}")),
        (!listed.borrow().is_empty()).then(|| {
            let label = if go { "Console limits reset" } else { "Resets" };
            format!("{label} {}", format_reset(resets))
        }),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    let mut props = SelectProps::new("Usage", options(local, &listed.borrow(), &None, error));
    props.description = Some(description);
    props.placeholder = Some("Search models".into());
    let (app, muted) = (cx.app.clone(), cx.theme.text.muted);
    props.empty_view = Some(Rc::new(move || {
        View::new(&app)
            .padding_x(DIALOG_LIST_INSET)
            .child(
                &Text::new(
                    &app,
                    "No limits apply to your models. Paid models stop only if the workspace runs out of credits.",
                )
                .fg(muted)
                .wrap(WrapMode::Word),
            )
            .as_any()
    }));
    let weak = Rc::downgrade(local);
    let chosen = listed.clone();
    props.on_select = Some(Rc::new(bind!(weak, |local, option: &SelectOption<String>| {
        let model = chosen.borrow().iter().find(|row| key(&row.model) == option.value).map(|row| row.model.clone());
        if let Some(model) = model {
            crate::dialogs::usage_model::show(&local, model);
        }
    })));
    let weak = Rc::downgrade(local);
    let refresh = Rc::downgrade(&handle);
    let refresh_pending = Rc::new(Cell::new(false));
    props.on_move = Some(Rc::new(move |option: &SelectOption<String>| {
        if active.borrow().as_ref() == Some(&option.value) {
            return;
        }
        *active.borrow_mut() = Some(option.value.clone());
        let Some(local) = weak.upgrade() else { return };
        if refresh_pending.replace(true) {
            return;
        }
        let (weak, refresh, refresh_pending) = (weak.clone(), refresh.clone(), refresh_pending.clone());
        let (active, listed) = (active.clone(), listed.clone());
        // A burst of navigation needs only its latest footer. Do not refresh a retired select.
        local.app.defer(move |_| {
            refresh_pending.set(false);
            let (Some(local), Some(slot)) = (weak.upgrade(), refresh.upgrade()) else { return };
            let select = slot.borrow().clone();
            if let Some(select) = select {
                select.set_options(options(&local, &listed.borrow(), &active.borrow(), error));
            }
        });
    }));
    let (view, select) = select::select(cx, props);
    *handle.borrow_mut() = Some(select);
    // Closing (including a theme rebuild) retires the select for deferred refreshes.
    cx.on_close(opentui::keymap::Disposer::new(move || drop(handle.take())));
    view
}

/// The workspace's Go allowance, then what the Console limits leave each model.
fn options(local: &Local, rows: &[Row], active: &Option<String>, error: Color) -> Vec<SelectOption<String>> {
    let go = local.with_usage(|state| state.flatten().and_then(|info| info.go.clone()));
    let category = go.is_some().then(|| "Console limits".to_owned());
    let mut options = go.map_or_else(Vec::new, |go| {
        [("5-hour", go.rolling), ("Weekly", go.weekly), ("Monthly", go.monthly)]
            .map(|(title, meter)| {
                let mut option = SelectOption::new(title, format!("go:{title}"))
                    .category("OpenCode Go")
                    .description(format!("resets {}", format_reset(meter.resets_at)))
                    .footer(format!("{}% used", (meter.percent + 0.5).floor()));
                option.footer_color = meter.limited.then_some(error);
                option
            })
            .into()
    });
    // Spend shared between models would look counted twice on every row, so only the selected one shows it.
    let first = options.first().map(|option| option.value.clone()).or_else(|| rows.first().map(|row| key(&row.model)));
    let selected = active.clone().or(first);
    options.extend(rows.iter().map(|row| {
        let value = key(&row.model);
        let mut option = SelectOption::new(row.model.name.clone(), value.clone());
        option.category = category.clone();
        if selected.as_ref() == Some(&value) {
            option.footer = Some(format!("{} left", format_dollars(row.usage.left)));
        }
        if matches!(row.level, Level::Out | Level::Reached) {
            option.footer_color = Some(error);
        }
        option
    }));
    options
}

pub(crate) fn message(cx: &DialogCx, title: &str, text: &str, wrap: bool) -> View {
    let head = header(cx, HeaderProps::new(title));
    let body = Text::new(&cx.app, text).fg(cx.theme.text.muted);
    if wrap {
        body.wrap(WrapMode::Word);
    }
    layout(cx, &head, &body, None)
}

#[cfg(test)]
mod prompt_label_tests {
    use super::*;
    use serde_json::json;

    fn model() -> ModelInfo {
        serde_json::from_value(json!({
            "id":"chat","modelID":"chat","providerID":"opencode","name":"Chat","enabled":true,
            "status":"active","capabilities":{"tools":true,"input":["text"],"output":["text"]},
            "cost":[{"input":10.0,"output":30.0,"cache":{"read":0,"write":0}}],
            "limit":{"context":200000,"output":32000},"time":{"released":0},"variants":[],
        })).unwrap()
    }

    fn provider(id: &str) -> ProviderInfo {
        serde_json::from_value(json!({
            "id":id,"name":"Provider","integrationID":"opencode","activation":"auto","package":"@test",
        })).unwrap()
    }

    fn limits() -> UsageLimitsInfo {
        serde_json::from_value(json!({
            "workspace":{"id":"workspace","usageURL":"https://example.invalid"},
            "budgets":[
                {"id":"all","limit":10,"spent":1,"scope":"each","per":"set","coverage":"all",
                    "models":[],"vendors":[],"picked":false,"shared":false,"resetsAt":1},
                {"id":"model","limit":10,"spent":2,"scope":"each","per":"model","coverage":"models",
                    "models":[{"providerID":"opencode","modelID":"chat","name":"Chat","spent":3},
                              {"providerID":"opencode","modelID":"chat","name":"Duplicate","spent":99}],
                    "vendors":[],"picked":false,"shared":false,"resetsAt":2},
            ],
        })).unwrap()
    }

    fn detailed_label(info: &UsageLimitsInfo, model: &ModelInfo, provider: Option<&ProviderInfo>) -> Option<(String,bool)> {
        let usage = model_usage(info, model, provider)?;
        match level(&usage, model) {
            Level::Plenty => None,
            Level::Reached => Some(("Limit reached".to_owned(),true)),
            level => Some((format!("{} left", format_dollars(usage.left)),level == Level::Out)),
        }
    }

    #[test]
    fn limit_model_names_only_need_the_first_three_and_the_total() {
        let mut info = limits();
        let budget = &mut info.budgets[1];
        let template = budget.models[0].clone();
        for len in [0, 1, 2, 3, 4, 1024] {
            budget.models = (0..len).map(|i| {
                let mut item = template.clone();
                item.name = format!("model-{i}");
                item
            }).collect();
            let all: Vec<&str> = budget.models.iter().map(|model| model.name.as_str()).collect();
            let expected = if len > 3 { format!("{} +{} more", all[..3].join(", "), len - 3) } else { all.join(", ") };
            assert_eq!(limit_models(budget), expected);
        }
    }

    #[test]
    fn prompt_label_matches_the_complete_detailed_limits() {
        let (console,go) = (provider("opencode"),provider("opencode-go"));
        let mut model=model();
        for cost in [0.0,1.0,10.0,f64::NAN] {
            model.cost[0].input=cost;
            for spent in [-0.0,0.0,4.0,8.0,8.01,9.999,10.0,11.0,f64::NAN,f64::INFINITY,f64::NEG_INFINITY] {
                for shared in [false,true] {
                    let mut info=limits();
                    info.budgets[0].spent=spent;
                    info.budgets[1].models[0].spent=Some(spent);
                    if shared {info.budgets[1].per=UsageLimitsBudgetPer::Set;info.budgets[1].spent=spent;}
                    for provider in [None,Some(&console),Some(&go)] {
                        assert_eq!(prompt_limit_label(&info,&model,provider),detailed_label(&info,&model,provider));
                        let expected = model_usage(&info, &model, provider).map(|usage| (
                            format_dollars(usage.left), matches!(level(&usage, &model), Level::Out | Level::Reached),
                        ));
                        assert_eq!(sidebar_limit_label(&info, &model, provider), expected);

                    }
                    info.budgets.clear();
                    assert_eq!(prompt_limit_label(&info,&model,Some(&console)),None);
                }
            }
        }
    }
}
