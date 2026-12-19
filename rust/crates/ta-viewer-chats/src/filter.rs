use crate::Error;
use std::collections::HashMap;

pub(crate) struct Filter {
    pub limit: i64,
    pub offset: i64,
    pub search: Option<String>,
    pub archived: Option<bool>,
    pub folder: Option<String>,
    pub folder_id: Option<i64>,
    pub folder_account_id: Option<i64>,
}

use ta_scope::query::{invalid, number};

impl Filter {
    pub fn parse(mut query: HashMap<String, String>) -> Result<Self, Error> {
        let mut errors = Vec::new();
        let limit = number(&query, "limit", Some(1), Some(1000), &mut errors).unwrap_or(50);
        let offset = number(&query, "offset", Some(0), None, &mut errors).unwrap_or(0);
        let archived =
            query
                .get("archived")
                .and_then(|input| match input.to_ascii_lowercase().as_str() {
                    "1" | "t" | "true" | "yes" | "y" | "on" => Some(true),
                    "0" | "f" | "false" | "no" | "n" | "off" => Some(false),
                    _ => {
                        let err = invalid(
                            "archived",
                            input,
                            "bool_parsing",
                            "Input should be a valid boolean, unable to interpret input",
                        );
                        errors.push(err);
                        None
                    }
                });
        let folder = query.remove("folder").filter(|s| !s.is_empty());
        let folder_id = number(&query, "folder_id", None, None, &mut errors);
        let folder_account_id = number(&query, "folder_account_id", None, None, &mut errors);
        if !errors.is_empty() {
            return Err(Error::Invalid(errors));
        }
        Ok(Self {
            limit,
            offset,
            archived,
            folder,
            folder_id,
            folder_account_id,
            search: query.remove("search").filter(|s| !s.is_empty()),
        })
    }
}

pub(crate) fn pattern(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}
