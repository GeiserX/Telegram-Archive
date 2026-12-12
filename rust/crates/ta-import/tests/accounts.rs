use std::collections::BTreeMap;
use ta_import::*;

#[derive(Default)]
struct Directory(BTreeMap<i64, (Option<i64>, String)>);

impl Accounts for Directory {
    fn find_owner(&mut self, owner: i64) -> Result<Option<i64>> {
        Ok(self
            .0
            .iter()
            .find(|(_, (id, _))| *id == Some(owner))
            .map(|(&id, _)| id))
    }

    fn set_label(&mut self, id: i64, label: &str) -> Result<()> {
        self.0.get_mut(&id).unwrap().1 = label.into();
        Ok(())
    }

    fn claim_default(&mut self, owner: i64, label: &str) -> Result<bool> {
        if let Some(row) = self.0.get_mut(&1)
            && row.0.is_none()
        {
            *row = (Some(owner), label.into());
            return Ok(true);
        }
        Ok(false)
    }

    fn create_account(&mut self, owner: i64, label: &str) -> Result<i64> {
        let id = self.0.len() as i64 + 1;
        self.0.insert(id, (Some(owner), label.into()));
        Ok(id)
    }
}

#[test]
fn first_slot_can_claim_only_unowned_migration_row_and_owner_wins_after_reorder() {
    let mut db = Directory::default();
    db.0.insert(1, (None, String::new()));
    assert_eq!(ensure_account(&mut db, 7, 2, "Second").unwrap(), 2);
    assert_eq!(db.0[&1].0, None);
    assert_eq!(ensure_account(&mut db, 7, 1, "Renamed").unwrap(), 2);
    assert_eq!(db.0[&2].1, "Renamed");
    assert_eq!(ensure_account(&mut db, 8, 1, "First").unwrap(), 1);
    assert_eq!(ensure_account(&mut db, 9, 1, "New").unwrap(), 3);
    assert_eq!(ensure_account(&mut db, 8, 3, "Moved").unwrap(), 1);
    assert_eq!(db.0[&1], (Some(8), "Moved".into()));
    assert_eq!(db.0.len(), 3);
}
