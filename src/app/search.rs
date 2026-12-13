use super::Input;

const SEARCH_LIMIT: usize = 128;

#[derive(Default)]
pub(crate) struct Search {
    pub query: String,
    pub editing: bool,
    rejected: bool,
}

pub(super) enum Edit {
    Changed,
    Redraw,
}

impl Search {
    pub(crate) fn label(&self) -> &str {
        if self.rejected {
            "限单行 128 字节"
        } else if self.query.is_empty() {
            "搜索节点"
        } else {
            &self.query
        }
    }

    pub(super) fn clear(&mut self) {
        self.query.clear();
        self.editing = false;
        self.rejected = false;
    }

    pub(super) fn update(&mut self, input: &Input) -> Option<Edit> {
        Some(match input {
            Input::SearchNodes => {
                self.editing = true;
                self.rejected = false;
                Edit::Redraw
            }
            Input::Enter if self.editing => {
                self.editing = false;
                self.rejected = false;
                Edit::Redraw
            }
            Input::Cancel if self.editing || !self.query.is_empty() => {
                self.clear();
                Edit::Changed
            }
            Input::DeletePrevious if self.editing => {
                self.rejected = false;
                self.query.pop();
                Edit::Changed
            }
            Input::Character(ch) if self.editing => self.append(ch.encode_utf8(&mut [0; 4])),
            Input::Paste(text) if self.editing => self.append(text.trim_end_matches(['\r', '\n'])),
            Input::PasteTooLong if self.editing => {
                self.rejected = true;
                Edit::Redraw
            }
            _ => return None,
        })
    }

    fn append(&mut self, text: &str) -> Edit {
        self.rejected =
            self.query.len() + text.len() > SEARCH_LIMIT || text.chars().any(char::is_control);
        if self.rejected {
            return Edit::Redraw;
        }
        self.query.push_str(text);
        Edit::Changed
    }

    pub(super) fn term(&self) -> String {
        self.query.trim().to_lowercase()
    }
}
