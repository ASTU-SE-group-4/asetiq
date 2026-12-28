//! Visual Media Gallery state, sorting, filtering, progressive loading, and selection (FR-20, NFR-11).

use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Image,
    Video,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaItem {
    pub id: u64,
    pub name: String,
    pub path: PathBuf,
    pub media_type: MediaType,
    pub size_bytes: u64,
    pub created_at_epoch: u64,
    pub tags: Vec<String>,
    pub is_duplicate: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortField {
    Name,
    Date,
    Size,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GalleryFilter {
    pub media_type: Option<MediaType>,
    pub query: String,
    pub duplicates_only: bool,
}

/// Manages gallery items, sorting, filtering, progressive loading, and selection.
#[derive(Debug, Clone)]
pub struct GalleryState {
    items: Vec<MediaItem>,
    sort_field: SortField,
    sort_order: SortOrder,
    filter: GalleryFilter,
    page_size: usize,
    loaded_count: usize,
    selected: HashSet<u64>,
    last_selected_id: Option<u64>,
}

impl GalleryState {
    pub fn new(items: Vec<MediaItem>, page_size: usize) -> Self {
        let page_size = page_size.max(1);
        let loaded_count = page_size.min(items.len());
        Self {
            items,
            sort_field: SortField::Date,
            sort_order: SortOrder::Desc,
            filter: GalleryFilter::default(),
            page_size,
            loaded_count,
            selected: HashSet::new(),
            last_selected_id: None,
        }
    }

    pub fn set_sort(&mut self, field: SortField, order: SortOrder) {
        self.sort_field = field;
        self.sort_order = order;
    }

    pub fn set_filter(&mut self, filter: GalleryFilter) {
        self.filter = filter;
        self.reset_pagination();
    }

    pub fn reset_pagination(&mut self) {
        let total = self.filtered_sorted_items().len();
        self.loaded_count = self.page_size.min(total);
    }

    /// Loads the next batch of items for progressive/lazy scrolling (FR-20, NFR-11).
    pub fn load_more(&mut self) -> usize {
        let total = self.filtered_sorted_items().len();
        self.loaded_count = (self.loaded_count + self.page_size).min(total);
        self.loaded_count
    }

    pub fn has_more(&self) -> bool {
        self.loaded_count < self.filtered_sorted_items().len()
    }

    /// Returns the currently visible slice of items after filtering, sorting, and pagination.
    pub fn visible_items(&self) -> Vec<&MediaItem> {
        let all = self.filtered_sorted_items();
        all.into_iter().take(self.loaded_count).collect()
    }

    pub fn total_matching(&self) -> usize {
        self.filtered_sorted_items().len()
    }

    pub fn select_single(&mut self, id: u64) {
        self.selected.clear();
        self.selected.insert(id);
        self.last_selected_id = Some(id);
    }

    pub fn toggle_select(&mut self, id: u64) {
        if !self.selected.remove(&id) {
            self.selected.insert(id);
        }
        self.last_selected_id = Some(id);
    }

    pub fn select_range(&mut self, target_id: u64) {
        let visible_ids: Vec<u64> = self.visible_items().iter().map(|i| i.id).collect();
        let Some(anchor_id) = self.last_selected_id else {
            self.select_single(target_id);
            return;
        };
        let Some(start) = visible_ids.iter().position(|&id| id == anchor_id) else {
            self.select_single(target_id);
            return;
        };
        let Some(end) = visible_ids.iter().position(|&id| id == target_id) else {
            return;
        };
        let (lo, hi) = if start <= end { (start, end) } else { (end, start) };
        for &id in &visible_ids[lo..=hi] {
            self.selected.insert(id);
        }
    }

    pub fn clear_selection(&mut self) {
        self.selected.clear();
        self.last_selected_id = None;
    }

    pub fn selected_ids(&self) -> &HashSet<u64> {
        &self.selected
    }

    pub fn selected_items(&self) -> Vec<&MediaItem> {
        self.items
            .iter()
            .filter(|item| self.selected.contains(&item.id))
            .collect()
    }

    fn filtered_sorted_items(&self) -> Vec<&MediaItem> {
        let q = self.filter.query.trim().to_lowercase();
        let mut out: Vec<&MediaItem> = self
            .items
            .iter()
            .filter(|item| {
                if let Some(mt) = self.filter.media_type {
                    if item.media_type != mt {
                        return false;
                    }
                }
                if self.filter.duplicates_only && !item.is_duplicate {
                    return false;
                }
                if !q.is_empty() {
                    let name_match = item.name.to_lowercase().contains(&q);
                    let tag_match = item.tags.iter().any(|t| t.to_lowercase().contains(&q));
                    if !name_match && !tag_match {
                        return false;
                    }
                }
                true
            })
            .collect();

        out.sort_by(|a, b| {
            let ord = match self.sort_field {
                SortField::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                SortField::Date => a.created_at_epoch.cmp(&b.created_at_epoch),
                SortField::Size => a.size_bytes.cmp(&b.size_bytes),
            };
            match self.sort_order {
                SortOrder::Asc => ord,
                SortOrder::Desc => ord.reverse(),
            }
        });

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_items() -> Vec<MediaItem> {
        vec![
            MediaItem {
                id: 1,
                name: "zebra.jpg".into(),
                path: PathBuf::from("images/zebra.jpg"),
                media_type: MediaType::Image,
                size_bytes: 500,
                created_at_epoch: 100,
                tags: vec!["wildlife".into()],
                is_duplicate: false,
            },
            MediaItem {
                id: 2,
                name: "alpha.mp4".into(),
                path: PathBuf::from("videos/alpha.mp4"),
                media_type: MediaType::Video,
                size_bytes: 2000,
                created_at_epoch: 300,
                tags: vec!["trip".into()],
                is_duplicate: true,
            },
            MediaItem {
                id: 3,
                name: "beach.png".into(),
                path: PathBuf::from("images/beach.png"),
                media_type: MediaType::Image,
                size_bytes: 1200,
                created_at_epoch: 200,
                tags: vec!["summer".into()],
                is_duplicate: false,
            },
        ]
    }

    #[test]
    fn progressive_loading_and_sorting() {
        let mut gallery = GalleryState::new(sample_items(), 2);
        assert_eq!(gallery.visible_items().len(), 2);
        assert!(gallery.has_more());

        gallery.load_more();
        assert_eq!(gallery.visible_items().len(), 3);
        assert!(!gallery.has_more());

        gallery.set_sort(SortField::Name, SortOrder::Asc);
        let names: Vec<&str> = gallery.visible_items().iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["alpha.mp4", "beach.png", "zebra.jpg"]);
    }

    #[test]
    fn filtering_by_type_and_query() {
        let mut gallery = GalleryState::new(sample_items(), 10);
        gallery.set_filter(GalleryFilter {
            media_type: Some(MediaType::Image),
            query: "summer".into(),
            duplicates_only: false,
        });
        assert_eq!(gallery.total_matching(), 1);
        assert_eq!(gallery.visible_items()[0].id, 3);
    }

    #[test]
    fn single_toggle_and_range_selection() {
        let mut gallery = GalleryState::new(sample_items(), 10);
        gallery.set_sort(SortField::Name, SortOrder::Asc);
        gallery.select_single(2);
        gallery.select_range(1);
        assert_eq!(gallery.selected_ids().len(), 3);

        gallery.toggle_select(3);
        assert!(!gallery.selected_ids().contains(&3));
        assert_eq!(gallery.selected_ids().len(), 2);
    }
}
