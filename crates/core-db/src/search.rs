//! Conditions of list queries, from the checked filters of `blueprint_query`.

use blueprint_query::{Period, SearchText};
use sea_orm::sea_query::{Expr, ExprTrait, Func, IntoColumnRef, LikeExpr, SimpleExpr};
use sea_orm::{ColumnTrait, Condition, DbErr};
use time::OffsetDateTime;

/// Rows whose `column` lies in `period`.
pub fn within<C: ColumnTrait>(column: C, period: &Period) -> Result<Condition, DbErr> {
    let instant = |ms: i64| {
        OffsetDateTime::from_unix_timestamp(ms.div_euclid(1_000))
            .map_err(|e| DbErr::Custom(e.to_string()))
    };
    let mut rows = Condition::all();
    if let Some(start) = period.start_ms() {
        rows = rows.add(column.gte(instant(start)?));
    }
    if let Some(end) = period.end_ms() {
        rows = rows.add(column.lt(instant(end)?));
    }
    Ok(rows)
}

/// Rows whose `column` contains `text` as it is written, ignoring case.
/// SQLite folds the case of ASCII letters only. No index helps, so use it on
/// lists for administrators, not for public search.
pub fn contains<C: IntoColumnRef>(column: C, text: &SearchText) -> SimpleExpr {
    let mut pattern = String::from("%");
    for c in text.as_str().to_lowercase().chars() {
        if matches!(c, '!' | '%' | '_') {
            pattern.push('!');
        }
        pattern.push(c);
    }
    pattern.push('%');
    Expr::expr(Func::lower(Expr::col(column))).like(LikeExpr::new(pattern).escape('!'))
}
