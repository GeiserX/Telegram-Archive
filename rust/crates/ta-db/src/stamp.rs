//! A timestamp bind that writes SQLite text the way 9.x does.
use chrono::NaiveDateTime;
use sqlx::{Encode, Postgres, Sqlite, Type, encode::IsNull, error::BoxDynError};

/// SQLAlchemy's SQLite DATETIME codec always writes six fractional digits,
/// and SQLite compares these values as text. A raw chrono bind writes 0, 3,
/// 6 or 9 digits, so `2026-01-01 00:00:00` sorts before
/// `2026-01-01 00:00:00.000000`. PostgreSQL keeps the native timestamp bind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp(pub NaiveDateTime);

impl Stamp {
    /// The SQLite text of this time.
    pub fn sqlite_text(&self) -> String {
        self.0.format("%F %T%.6f").to_string()
    }
}

impl<DB: sqlx::Database> Type<DB> for Stamp
where
    NaiveDateTime: Type<DB>,
{
    fn type_info() -> DB::TypeInfo {
        <NaiveDateTime as Type<DB>>::type_info()
    }
}

impl Encode<'_, Sqlite> for Stamp {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::sqlite::SqliteArgumentsBuffer,
    ) -> Result<IsNull, BoxDynError> {
        Encode::<Sqlite>::encode(self.sqlite_text(), buf)
    }
}

impl Encode<'_, Postgres> for Stamp {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> Result<IsNull, BoxDynError> {
        Encode::<Postgres>::encode(self.0, buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_text_always_has_six_fractional_digits() {
        let at = |nanos| {
            chrono::NaiveDate::from_ymd_opt(2026, 1, 2)
                .unwrap()
                .and_hms_nano_opt(3, 4, 5, nanos)
                .unwrap()
        };
        assert_eq!(Stamp(at(0)).sqlite_text(), "2026-01-02 03:04:05.000000");
        assert_eq!(
            Stamp(at(120_000_000)).sqlite_text(),
            "2026-01-02 03:04:05.120000"
        );
        assert_eq!(
            Stamp(at(123_456_789)).sqlite_text(),
            "2026-01-02 03:04:05.123456"
        );
    }
}
