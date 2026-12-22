use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _};
use gpui_kit::{
    div, px, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window,
};

/// Operators supported by the condition builder; mirrors the web studio's
/// filter operator set and compiles onto the server filter expression.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FilterOperator {
    Eq,
    Ne,
    Gt,
    Lt,
    Ge,
    Le,
    Contains,
    StartsWith,
    EndsWith,
}

impl FilterOperator {
    const ALL: [Self; 9] = [
        Self::Eq,
        Self::Ne,
        Self::Gt,
        Self::Lt,
        Self::Ge,
        Self::Le,
        Self::Contains,
        Self::StartsWith,
        Self::EndsWith,
    ];

    pub fn next(self) -> Self {
        let index = Self::ALL.iter().position(|item| *item == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }

    pub fn token(self) -> &'static str {
        match self {
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Gt => ">",
            Self::Lt => "<",
            Self::Ge => ">=",
            Self::Le => "<=",
            Self::Contains => "CONTAINS",
            Self::StartsWith => "STARTS WITH",
            Self::EndsWith => "ENDS WITH",
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::Eq => "dataBrowser.op.eq",
            Self::Ne => "dataBrowser.op.ne",
            Self::Gt => "dataBrowser.op.gt",
            Self::Lt => "dataBrowser.op.lt",
            Self::Ge => "dataBrowser.op.ge",
            Self::Le => "dataBrowser.op.le",
            Self::Contains => "dataBrowser.op.contains",
            Self::StartsWith => "dataBrowser.op.startsWith",
            Self::EndsWith => "dataBrowser.op.endsWith",
        }
    }
}

/// One editable filter condition row.
pub struct ConditionRow {
    pub field: Entity<InputState>,
    pub operator: FilterOperator,
    pub value: Entity<InputState>,
}

/// Shared filter/sort/page-size controls used by the data browser. The view
/// owns the entities; this helper only builds them and renders one compact
/// row so every list view keeps the same control order.
pub struct FilterControls {
    pub sort_by: Entity<InputState>,
    pub descending: bool,
    pub logic_or: bool,
    pub conditions: Vec<ConditionRow>,
}

impl FilterControls {
    pub fn new<V: 'static>(window: &mut Window, cx: &mut Context<V>) -> Self {
        let sort_by = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t(
                "filter.sortPlaceholder",
                crate::i18n::locale(cx),
            ))
        });
        Self {
            sort_by,
            descending: false,
            logic_or: false,
            conditions: Vec::new(),
        }
    }

    pub fn sort_text(&self, cx: &App) -> String {
        self.sort_by.read(cx).value().to_string()
    }

    pub fn sort_order(&self) -> &'static str {
        if self.descending {
            "DESC"
        } else {
            "ASC"
        }
    }

    pub fn add_condition<V: 'static>(&mut self, window: &mut Window, cx: &mut Context<V>) {
        let locale = crate::i18n::locale(cx);
        let field = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t("dataBrowser.op.field", locale))
        });
        let value = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t("dataBrowser.op.value", locale))
        });
        self.conditions.push(ConditionRow {
            field,
            operator: FilterOperator::Eq,
            value,
        });
    }

    pub fn remove_condition(&mut self, index: usize) {
        if index < self.conditions.len() {
            self.conditions.remove(index);
        }
    }

    pub fn clear_conditions(&mut self) {
        self.conditions.clear();
        self.logic_or = false;
    }

    /// Compile the condition rows into a server filter expression. Returns
    /// `Ok(None)` when no condition is set and `Err(message)` when a row has
    /// an invalid property identifier or a value without a property.
    pub fn compile<V: 'static>(&self, cx: &Context<V>) -> Result<Option<String>, String> {
        let locale = crate::i18n::locale(cx);
        let mut parts = Vec::new();
        for row in &self.conditions {
            let field = row.field.read(cx).value().trim().to_string();
            let value = row.value.read(cx).value().trim().to_string();
            if field.is_empty() {
                if value.is_empty() {
                    continue;
                }
                return Err(crate::i18n::t("dataBrowser.op.fieldRequired", locale).to_string());
            }
            if !is_identifier(&field) {
                return Err(crate::i18n::tf(
                    "dataBrowser.op.invalidField",
                    locale,
                    field,
                ));
            }
            parts.push(format!(
                "{field} {} {}",
                row.operator.token(),
                serialize_value(&value)
            ));
        }
        if parts.is_empty() {
            return Ok(None);
        }
        let joiner = if self.logic_or { " OR " } else { " AND " };
        Ok(Some(parts.join(joiner)))
    }

    pub fn render<V: 'static>(&self, cx: &Context<V>) -> impl IntoElement {
        let theme = cx.theme().clone();
        h_flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w(px(160.))
                    .flex_shrink_0()
                    .child(Input::new(&self.sort_by)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(self.sort_order())),
            )
    }
}

/// Property names are restricted to plain identifiers so user input can never
/// inject extra tokens into the generated predicate.
pub fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Quote and escape a condition value. Numeric and boolean literals are sent
/// bare, everything else becomes a single-quoted string.
pub fn serialize_value(raw: &str) -> String {
    if raw == "true" || raw == "false" {
        return raw.to_string();
    }
    if raw.parse::<f64>().is_ok() {
        return raw.to_string();
    }
    let cleaned: String = raw.chars().filter(|ch| !ch.is_control()).collect();
    let escaped = cleaned.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

/// Render one labeled field used by management forms.
pub fn form_row<V: 'static>(
    label: &'static str,
    field: Entity<InputState>,
    cx: &Context<V>,
) -> impl IntoElement {
    v_flex()
        .gap_1()
        .min_w_0()
        .child(
            div()
                .text_size(px(12.))
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(Input::new(&field))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_rules() {
        assert!(is_identifier("name"));
        assert!(is_identifier("_private1"));
        assert!(!is_identifier(""));
        assert!(!is_identifier("1abc"));
        assert!(!is_identifier("a.b"));
        assert!(!is_identifier("a b"));
    }

    #[test]
    fn value_serialization() {
        assert_eq!(serialize_value("42"), "42");
        assert_eq!(serialize_value("3.5"), "3.5");
        assert_eq!(serialize_value("true"), "true");
        assert_eq!(serialize_value("hello"), "'hello'");
        assert_eq!(serialize_value("it's"), "'it\\'s'");
    }

    #[test]
    fn operator_cycle_covers_all() {
        let mut op = FilterOperator::Eq;
        let mut seen = vec![op];
        for _ in 0..8 {
            op = op.next();
            seen.push(op);
        }
        assert_eq!(seen.len(), 9);
        assert_eq!(op.next(), FilterOperator::Eq);
        assert_eq!(FilterOperator::StartsWith.token(), "STARTS WITH");
    }
}
