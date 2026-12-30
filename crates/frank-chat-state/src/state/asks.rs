use super::*;
/// An `ask` the model is waiting on: its questions, the answers given so far, and where the picker stands.
#[derive(Debug)]
pub struct AskPrompt {
    pub request: AskRequest,
    /// Index of the question on screen.
    pub index: usize,
    /// Row under the picker cursor: the options, then the Other row (labelled by the request's
    /// `other_label`, when `has_other`), then, for a multi question, `Done selecting`.
    pub cursor: usize,
    /// Options of the question on screen that are ticked, by index, in the order they were ticked.
    /// Only a multi question ticks them.
    pub ticked: Vec<usize>,
    pub answers: Vec<Answer>,
    /// Open while the user types a custom answer.
    pub editor: Option<InputBuffer>,
}

impl AskPrompt {
    fn new(request: AskRequest) -> Self {
        let mut prompt = Self {
            request,
            index: 0,
            cursor: 0,
            ticked: Vec::new(),
            answers: Vec::new(),
            editor: None,
        };
        prompt.open_question();
        prompt
    }

    /// Sets the picker for the question on screen: the cursor on its recommended option, no box
    /// ticked. An out-of-range index clamps as OMP does: to the last option of a multi question
    /// (ask.ts:329) and to the last row of a single-choice one, `Other` when it has one (ask.ts:411-421).
    fn open_question(&mut self) {
        let question = &self.request.questions[self.index];
        let last_row = if question.multi {
            question.options.len().saturating_sub(1)
        } else {
            self.answer_rows().saturating_sub(1)
        };
        self.cursor = question.recommended.unwrap_or(0).min(last_row);
        self.ticked.clear();
    }

    fn question(&self) -> &Question {
        &self.request.questions[self.index]
    }

    /// Whether the question on screen has the Other row. An empty `other_label` means the asker takes no typed
    /// answer. A single-choice question with no options keeps the row, the only way left to answer it.
    fn has_other(&self) -> bool {
        let question = self.question();
        !self.request.other_label.is_empty() || (question.options.is_empty() && !question.multi)
    }

    /// The options and the Other row: the rows above `Done selecting`.
    fn answer_rows(&self) -> usize {
        self.question().options.len() + usize::from(self.has_other())
    }

    /// The labels of the ticked options, in the order they were ticked.
    fn ticked_labels(&self) -> Vec<String> {
        self.ticked
            .iter()
            .map(|&index| self.question().options[index].label.clone())
            .collect()
    }
}

impl ChatState {
    /// Replaces the texts the chat draws with the configured theme's.
    pub fn set_texts(&mut self, texts: frank_theme::chat_theme::Look) {
        self.texts = texts;
    }

    /// Whether the input box is the custom `/tree` summary prompt: Enter summarises, Esc goes back.
    pub fn tree_custom_pending(&self) -> bool {
        matches!(self.tree_move, Some(TreeMove::Custom(_)))
    }

    /// Whether the input box is the `/tree` label prompt: Enter writes the label, Esc goes back.
    pub fn tree_label_pending(&self) -> bool {
        matches!(self.tree_move, Some(TreeMove::Label(_)))
    }

    /// Shows `request` when no `ask` is open, otherwise queues it behind the open one.
    pub fn push_ask(&mut self, request: AskRequest) {
        self.asks.push_back(request);
        self.open_next_ask();
        self.set_current_tab_state();
    }

    /// Opens the oldest queued request when none is open.
    fn open_next_ask(&mut self) {
        if self.ask.is_none() {
            while self
                .asks
                .front()
                .is_some_and(|request| request.reply.is_closed())
            {
                self.asks.pop_front();
            }
            self.ask = self.asks.pop_front().map(AskPrompt::new);
            if self.ask.is_some() {
                self.sidebar.fx_trigger(FxSurface::AskPicker, None);
            }
        }
    }

    /// Records `answer` for the question on screen. After the last question the answers go back to
    /// the tool and the next queued request opens.
    pub fn answer_ask(&mut self, answer: Answer) {
        let Some(prompt) = self.ask.as_mut() else {
            return;
        };
        prompt.answers.push(answer);
        prompt.index += 1;
        prompt.editor = None;
        if prompt.index < prompt.request.questions.len() {
            prompt.open_question();
            return;
        }
        if let Some(done) = self.ask.take() {
            // Only an answer that reached its ask starts a turn; a dead reply leaves nothing to hold for.
            self.answer_sent = done.request.reply.send(done.answers).is_ok();
        }
        self.open_next_ask();
        self.set_current_tab_state();
    }

    /// Drops the open `ask` when another client answered it, which closes its reply, and opens the
    /// next queued one. Returns whether it dropped one.
    pub fn drop_closed_ask(&mut self) -> bool {
        if self
            .ask
            .as_ref()
            .is_some_and(|prompt| prompt.request.reply.is_closed())
        {
            self.ask = None;
            self.open_next_ask();
            self.set_current_tab_state();
            return true;
        }
        false
    }

    /// Drops the open `ask` and every queued one. Their reply senders close, which the asking tool
    /// reports as an abort.
    pub fn clear_asks(&mut self) {
        self.ask = None;
        self.asks.clear();
        self.set_current_tab_state();
    }

    /// Moves the picker cursor one row up or down, stopping at the first and last rows.
    pub fn move_ask_cursor(&mut self, down: bool) {
        let Some(prompt) = self.ask.as_mut() else {
            return;
        };
        let last = prompt.answer_rows() + usize::from(prompt.question().multi) - 1;
        prompt.cursor = if down {
            (prompt.cursor + 1).min(last)
        } else {
            prompt.cursor.saturating_sub(1)
        };
    }

    /// A tap on list row `row` (Tern's `select` event): the picker cursor moves there and the row is picked, as Enter
    /// picks it. Ignored while the answer editor is open, or when `row` is past the last row.
    pub fn tap_ask_row(&mut self, row: usize) {
        let Some(prompt) = self.ask.as_mut() else {
            return;
        };
        let rows = prompt.answer_rows() + usize::from(prompt.question().multi);
        if prompt.editor.is_some() || row >= rows {
            return;
        }
        prompt.cursor = row;
        self.pick_ask_row();
    }

    /// Whether the open ask's question takes several answers. `false` when no ask is open.
    pub fn ask_is_multi(&self) -> bool {
        self.ask.as_ref().is_some_and(|prompt| prompt.question().multi)
    }

    /// A printable key pressed on the option list opens the Other editor with it, so typed text is not lost.
    /// Returns false when the question has no Other row, and the key goes to the chat draft instead.
    pub fn type_into_ask(&mut self, c: char) -> bool {
        let paste = (self.paste_marker_lines, self.paste_marker_chars);
        let Some(prompt) = self.ask.as_mut() else {
            return false;
        };
        if !prompt.has_other() {
            return false;
        }
        let mut editor = InputBuffer::default();
        editor.set_paste_marker(paste.0, paste.1);
        editor.insert_char(c);
        prompt.cursor = prompt.question().options.len();
        prompt.editor = Some(editor);
        true
    }

    /// The open answer editor, for an edit Tern sent to it. `None` while the option list is open.
    pub fn ask_editor_mut(&mut self) -> Option<&mut InputBuffer> {
        self.ask.as_mut()?.editor.as_mut()
    }

    /// Enter on the list. An option toggles its box in a multi question and answers a single one.
    /// `Done selecting` answers a multi question with the checked labels; `Other` opens the editor.
    pub fn pick_ask_row(&mut self) {
        let Some(prompt) = self.ask.as_mut() else {
            return;
        };
        let options = prompt.question().options.len();
        let multi = prompt.question().multi;
        let row = prompt.cursor;
        if row == options && prompt.has_other() {
            let mut editor = InputBuffer::default();
            editor.set_paste_marker(self.paste_marker_lines, self.paste_marker_chars);
            prompt.editor = Some(editor);
        } else if multi && row == prompt.answer_rows() {
            let selected = prompt.ticked_labels();
            self.answer_ask(Answer {
                selected,
                custom: None,
            });
        } else if multi {
            if let Some(at) = prompt.ticked.iter().position(|&index| index == row) {
                prompt.ticked.remove(at);
            } else {
                prompt.ticked.push(row);
            }
        } else {
            let selected = vec![prompt.question().options[row].label.clone()];
            self.answer_ask(Answer {
                selected,
                custom: None,
            });
        }
    }

    /// Enter in the editor. The typed text becomes the answer; blank text closes the editor and
    /// returns to the option list.
    pub fn submit_ask_text(&mut self) {
        let Some(prompt) = self.ask.as_mut() else {
            return;
        };
        let Some(editor) = prompt.editor.as_ref() else {
            return;
        };
        let text = editor.expanded().trim().to_owned();
        if text.is_empty() {
            prompt.editor = None;
            return;
        }
        let selected = if prompt.question().multi {
            prompt.ticked_labels()
        } else {
            Vec::new()
        };
        self.answer_ask(Answer {
            selected,
            custom: Some(text),
        });
    }

    /// What the picker draws, or `None` when no `ask` is open. The rows are the options, then
    /// the Other row when `has_other`, drawn from the request's `other_label`. The picker adds the Done row,
    /// the recommended mark and the progress; `recommended` is set only for a single question.
    pub fn ask_view(&self) -> Option<AskView<'_>> {
        let prompt = self.ask.as_ref()?;
        let question = prompt.question();
        let mut options: Vec<(String, Option<&str>)> = question
            .options
            .iter()
            .map(|option| (option.label.clone(), option.description.as_deref()))
            .collect();
        if prompt.has_other() {
            options.push((prompt.request.other_label.clone(), None));
        }
        let total = prompt.request.questions.len();
        Some(AskView {
            question: question.question.as_str(),
            progress: (total > 1).then_some((prompt.index + 1, total)),
            batch: if total > 1 {
                prompt
                    .request
                    .questions
                    .iter()
                    .map(|question| frank_tui_chat::chat::model::AskSummary {
                        question: &question.question,
                        recommendation: question
                            .recommended_index()
                            .map(|index| question.options[index].label.as_str()),
                    })
                    .collect()
            } else {
                Vec::new()
            },
            options,
            recommended: question.recommended_index().filter(|_| !question.multi),
            cursor: prompt.cursor,
            checked: question.multi.then(|| {
                (0..question.options.len())
                    .map(|index| prompt.ticked.contains(&index))
                    .collect()
            }),
            editor: prompt
                .editor
                .as_ref()
                .map(|buffer| (buffer.lines(), buffer.cursor())),
            preview: prompt.request.preview.as_deref(),
            draft: !self.input.lines().iter().all(String::is_empty),
            stops_reply: self.stops_reply(),
        })
    }
}
