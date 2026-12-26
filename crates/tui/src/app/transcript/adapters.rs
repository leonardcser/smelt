use super::*;

pub(crate) struct TranscriptDisplayDocument<'a> {
    document: &'a mut TranscriptDocument,
    lua: &'a crate::lua::LuaRuntime,
    width: u16,
    theme: &'a Theme,
}

impl<'a> TranscriptDisplayDocument<'a> {
    pub(crate) fn new(
        document: &'a mut TranscriptDocument,
        lua: &'a crate::lua::LuaRuntime,
        width: u16,
        theme: &'a Theme,
    ) -> Self {
        Self {
            document,
            lua,
            width,
            theme,
        }
    }
}

impl DisplayDocument for TranscriptDisplayDocument<'_> {
    fn snapshot(&mut self) -> DisplaySnapshot {
        DisplaySnapshot {
            generation: self.document.projection_generation(),
            total_rows: self.document.total_rows(self.lua, self.width),
        }
    }

    fn materialize(
        &mut self,
        range: std::ops::Range<smelt_edit::RowIndex>,
    ) -> smelt_edit::DisplayRows {
        self.document
            .display_rows(self.lua, self.width, self.theme, range)
    }

    fn copy_range(
        &mut self,
        range: DocRange,
        markdown: smelt_edit::BlockMarkdown,
    ) -> Option<smelt_edit::CopyOutput> {
        Some(
            self.document
                .copy_range(self.lua, self.width, self.theme, range, markdown),
        )
    }

    fn keep_marks(&mut self, marks: smelt_edit::DocMarks) -> smelt_edit::DocMarks {
        self.document.keep_marks(self.lua, self.width, marks, true)
    }

    fn block_landing(
        &mut self,
        from: DocPosition,
        kind: char,
        forward: bool,
        count: usize,
    ) -> Option<DocPosition> {
        let roles = self.lua.shared().transcript_block_roles(kind)?;
        let direction = TranscriptNavigationDirection::from_forward(forward);
        self.document
            .block_landing(self.lua, self.width, from, &roles, direction, count)
    }
}
