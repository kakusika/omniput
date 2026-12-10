//! Updating Slint list models in place.
//!
//! Giving a list property a new model makes Slint rebuild every element of
//! the `for` that shows it, dropping the focus, hover and press state those
//! elements hold. [`sync_rows`] edits the model the property already holds
//! instead: equal rows stay untouched, changed rows are rewritten, and only
//! the surplus is appended or removed.

use slint::{Model, ModelRc, VecModel};

/// Makes `current` (the model a list property holds) contain `rows`, and
/// returns the model to store back: `current` itself, unless it is not a
/// `VecModel` yet (the property's initial empty model), in which case a new
/// one. A row that holds a nested model should reuse the nested model of the
/// row it replaces (synced with this same function), or it never compares
/// equal and is rewritten every time.
pub fn sync_rows<T: Clone + PartialEq + 'static>(current: ModelRc<T>, rows: Vec<T>) -> ModelRc<T> {
    let Some(model) = current.as_any().downcast_ref::<VecModel<T>>() else {
        return ModelRc::new(VecModel::from(rows));
    };
    let len = rows.len();
    for (i, row) in rows.into_iter().enumerate() {
        if i >= model.row_count() {
            model.push(row);
        } else if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
        }
    }
    while model.row_count() > len {
        model.remove(model.row_count() - 1);
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_equal_rows_and_the_model_itself() {
        let first = sync_rows(ModelRc::default(), vec![1, 2, 3]);
        let again = sync_rows(first.clone(), vec![1, 5, 3, 4]);
        // `ModelRc` equality is identity: the very same model came back.
        assert!(first == again);
        assert_eq!(again.iter().collect::<Vec<_>>(), vec![1, 5, 3, 4]);
        let shorter = sync_rows(again.clone(), vec![1]);
        assert!(again == shorter);
        assert_eq!(shorter.iter().collect::<Vec<_>>(), vec![1]);
    }
}
