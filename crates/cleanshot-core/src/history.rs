use std::mem;

use crate::document::{Document, PointF, RectF, Shape, ShapeEntry, ShapeId, SpotlightDim, Style};
use crate::selection::{inside, moved};
use crate::tool::Tool;

/// One edit to a document.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Puts a new shape on top of the others.
    Add {
        shape: Shape,
        style: Style,
    },
    Remove(ShapeId),
    /// Changes a shape in place, keeping its id and stacking position.
    Replace {
        id: ShapeId,
        shape: Shape,
        style: Style,
    },
    /// Moves a shape up or down the stack. A restack that leaves the shape where it is
    /// is not an edit, and there is nothing to undo for it.
    Restack {
        id: ShapeId,
        to: Restack,
    },
    /// `None` exports the whole image.
    SetCrop(Option<RectF>),
    SetDim(SpotlightDim),
}

/// Where [`Command::Restack`] moves a shape: past the one above or below it, or to the top or
/// bottom of the stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restack {
    Forward,
    Backward,
    Front,
    Back,
}

impl Command {
    /// `document` as the canvas shows it while this edit is only previewed: with the shape it
    /// adds, under an id no real shape has, or with the shape it changes. Any other edit leaves
    /// the shapes as they are.
    #[must_use]
    pub fn previewed_on(&self, document: &Document) -> Document {
        let mut shown = document.clone();
        match self {
            Command::Add { shape, style } => shown.shapes.push(ShapeEntry {
                id: ShapeId(u64::MAX),
                shape: shape.clone(),
                style: *style,
            }),
            Command::Replace { id, shape, style } => {
                if let Some(entry) = shown.shapes.iter_mut().find(|entry| entry.id == *id) {
                    entry.shape = shape.clone();
                    entry.style = *style;
                }
            }
            Command::Remove(_)
            | Command::Restack { .. }
            | Command::SetCrop(_)
            | Command::SetDim(_) => {}
        }
        shown
    }
}

impl Restack {
    /// Where in `document`'s stack this moves the shape `id`, bottom first, or `None` if it
    /// would stay where it is or the document has no such shape.
    #[must_use]
    pub fn index(self, document: &Document, id: ShapeId) -> Option<usize> {
        let from = position(document, id).ok()?;
        let top = document.shapes.len() - 1;
        let index = match self {
            Restack::Forward => (from + 1).min(top),
            Restack::Backward => from.saturating_sub(1),
            Restack::Front => top,
            Restack::Back => 0,
        };
        (index != from).then_some(index)
    }
}

/// Why [`History::apply`] refused a command.
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum CommandError {
    #[error("no shape has id {0:?}")]
    UnknownShape(ShapeId),
    #[error("the crop {0:?} is not a non-empty area inside the image")]
    CropOutsideImage(RectF),
}

/// A document with every edit made to it, each one undoable, without limit.
#[derive(Debug)]
pub struct History {
    document: Document,
    next_id: u64,
    undo: Vec<(Change, Edit)>,
    redo: Vec<(Change, Edit)>,
}

/// What an edit changed, so the editor can name the step to undo or redo: a shape,
/// by the tool that draws it, the crop or the spotlight dim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Shape(Tool),
    Crop,
    Dim,
}

/// A change that, applied, returns the change that reverts it.
#[derive(Debug)]
enum Edit {
    Insert { index: usize, entry: ShapeEntry },
    Remove(ShapeId),
    Replace(ShapeEntry),
    Restack { id: ShapeId, index: usize },
    SetCrop(Option<RectF>),
    SetDim(SpotlightDim),
}

/// The Crop tool at work: the tool it was picked from, which Apply and Cancel go back to, and
/// the crop being drawn, a draft kept out of the history until Apply.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cropping {
    back_to: Tool,
    draft: Option<RectF>,
}

impl Cropping {
    /// The Crop tool picked from `back_to` on `document`, its draft the document's crop.
    #[must_use]
    pub fn start(back_to: Tool, document: &Document) -> Self {
        Self {
            back_to,
            draft: document.crop(),
        }
    }

    /// The tool Apply and Cancel pick.
    #[must_use]
    pub fn back_to(self) -> Tool {
        self.back_to
    }

    /// Takes a crop `command` into the draft, or hands any other back for the history.
    ///
    /// # Errors
    ///
    /// [`CommandError::CropOutsideImage`] for a crop the history would refuse on `document`.
    pub fn take(
        &mut self,
        command: Command,
        document: &Document,
    ) -> Result<Option<Command>, CommandError> {
        match command {
            Command::SetCrop(Some(rect)) if !inside_image(rect, document) => {
                Err(CommandError::CropOutsideImage(rect))
            }
            Command::SetCrop(crop) => {
                self.draft = crop;
                Ok(None)
            }
            Command::Add { .. }
            | Command::Remove(_)
            | Command::Replace { .. }
            | Command::Restack { .. }
            | Command::SetDim(_) => Ok(Some(command)),
        }
    }

    /// `document` as the Crop tool shows it, and Copy and Save take it: with the draft crop.
    #[must_use]
    pub fn shown(self, document: &Document) -> Document {
        Document {
            crop: self.draft,
            ..document.clone()
        }
    }

    /// The one edit Apply makes to `document`: the draft crop, or `None` when it is the
    /// document's crop already.
    #[must_use]
    pub fn applied(self, document: &Document) -> Option<Command> {
        (self.draft != document.crop()).then_some(Command::SetCrop(self.draft))
    }

    /// Whether a double-click at `at` on `document` applies the crop: one inside the area
    /// the draft keeps.
    #[must_use]
    pub fn applied_by_double_click(self, document: &Document, at: PointF) -> bool {
        inside(self.shown(document).kept_area(), at)
    }
}

/// How far down and right of the last copy each paste lands, in image pixels.
const PASTE_STEP: PointF = PointF { x: 16.0, y: 16.0 };

/// A shape copied with Ctrl+C. Each paste adds it again on top, a step further down and right
/// than the paste before, so repeated pastes fan out rather than stack in one place.
#[derive(Clone, Debug, PartialEq)]
pub struct CopiedShape {
    shape: Shape,
    style: Style,
}

impl CopiedShape {
    /// A copy of `entry`'s shape and look; the first paste lands one step from it.
    #[must_use]
    pub fn of(entry: &ShapeEntry) -> Self {
        Self {
            shape: entry.shape.clone(),
            style: entry.style,
        }
    }

    /// The edit one paste makes.
    pub fn paste(&mut self) -> Command {
        self.shape = moved(&self.shape, PASTE_STEP);
        Command::Add {
            shape: self.shape.clone(),
            style: self.style,
        }
    }
}

impl History {
    /// Starts the history of `document`, with nothing to undo.
    #[must_use]
    pub fn new(document: Document) -> Self {
        let next_id = document
            .shapes
            .iter()
            .map(|entry| entry.id.0 + 1)
            .max()
            .unwrap_or(0);
        Self {
            document,
            next_id,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    /// The document with every applied edit, less those undone.
    #[must_use]
    pub fn document(&self) -> &Document {
        &self.document
    }

    /// Applies `command` and makes it the next edit to undo. Clears the edits to redo.
    ///
    /// # Errors
    ///
    /// [`CommandError::UnknownShape`] if the command names a shape the document lacks;
    /// [`CommandError::CropOutsideImage`] for a crop that is empty or reaches outside the image.
    /// The document is then unchanged.
    pub fn apply(&mut self, command: Command) -> Result<(), CommandError> {
        let shape_of = |id| {
            let index = position(&self.document, id)?;
            Ok(Change::Shape(Tool::drawing(
                &self.document.shapes[index].shape,
            )))
        };
        let (change, edit) = match command {
            Command::Add { shape, style } => {
                let id = ShapeId(self.next_id);
                self.next_id += 1;
                let change = Change::Shape(Tool::drawing(&shape));
                let index = self.document.shapes.len();
                let entry = ShapeEntry { id, shape, style };
                (change, Edit::Insert { index, entry })
            }
            Command::Remove(id) => (shape_of(id)?, Edit::Remove(id)),
            Command::Replace { id, shape, style } => (
                Change::Shape(Tool::drawing(&shape)),
                Edit::Replace(ShapeEntry { id, shape, style }),
            ),
            Command::Restack { id, to } => {
                let change = shape_of(id)?;
                let Some(index) = to.index(&self.document, id) else {
                    return Ok(());
                };
                (change, Edit::Restack { id, index })
            }
            Command::SetCrop(crop) => (Change::Crop, Edit::SetCrop(crop)),
            Command::SetDim(dim) => (Change::Dim, Edit::SetDim(dim)),
        };
        let inverse = edit.apply(&mut self.document)?;
        self.undo.push((change, inverse));
        self.redo.clear();
        Ok(())
    }

    /// Reverts the latest edit not yet undone. `Ok(false)` if there is none.
    ///
    /// # Errors
    ///
    /// A [`CommandError`] only if the history no longer matches its document, which no sequence
    /// of [`History`] calls produces.
    pub fn undo(&mut self) -> Result<bool, CommandError> {
        replay(&mut self.undo, &mut self.redo, &mut self.document)
    }

    /// Makes the latest undone edit again. `Ok(false)` if there is none.
    ///
    /// # Errors
    ///
    /// As for [`History::undo`].
    pub fn redo(&mut self) -> Result<bool, CommandError> {
        replay(&mut self.redo, &mut self.undo, &mut self.document)
    }

    /// What [`History::undo`] would change next, or `None` when there is nothing to undo.
    #[must_use]
    pub fn to_undo(&self) -> Option<Change> {
        self.undo.last().map(|(change, _)| *change)
    }

    /// What [`History::redo`] would change next, or `None` when there is nothing to redo.
    #[must_use]
    pub fn to_redo(&self) -> Option<Change> {
        self.redo.last().map(|(change, _)| *change)
    }
}

fn replay(
    from: &mut Vec<(Change, Edit)>,
    to: &mut Vec<(Change, Edit)>,
    document: &mut Document,
) -> Result<bool, CommandError> {
    let Some((change, edit)) = from.pop() else {
        return Ok(false);
    };
    to.push((change, edit.apply(document)?));
    Ok(true)
}

impl Edit {
    fn apply(self, document: &mut Document) -> Result<Edit, CommandError> {
        match self {
            Edit::Insert { index, entry } => {
                let id = entry.id;
                document.shapes.insert(index, entry);
                Ok(Edit::Remove(id))
            }
            Edit::Remove(id) => {
                let index = position(document, id)?;
                let entry = document.shapes.remove(index);
                Ok(Edit::Insert { index, entry })
            }
            Edit::Replace(entry) => {
                let index = position(document, entry.id)?;
                Ok(Edit::Replace(mem::replace(
                    &mut document.shapes[index],
                    entry,
                )))
            }
            Edit::Restack { id, index } => {
                let from = position(document, id)?;
                let entry = document.shapes.remove(from);
                document.shapes.insert(index, entry);
                Ok(Edit::Restack { id, index: from })
            }
            Edit::SetCrop(crop) => {
                if let Some(rect) = crop
                    && !inside_image(rect, document)
                {
                    return Err(CommandError::CropOutsideImage(rect));
                }
                Ok(Edit::SetCrop(mem::replace(&mut document.crop, crop)))
            }
            Edit::SetDim(dim) => Ok(Edit::SetDim(mem::replace(&mut document.dim, dim))),
        }
    }
}

fn position(document: &Document, id: ShapeId) -> Result<usize, CommandError> {
    document
        .shapes
        .iter()
        .position(|entry| entry.id == id)
        .ok_or(CommandError::UnknownShape(id))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "image sides are far below 2^24, where f32 stops being exact"
)]
fn inside_image(rect: RectF, document: &Document) -> bool {
    rect.width > 0.0
        && rect.height > 0.0
        && rect.x >= 0.0
        && rect.y >= 0.0
        && rect.x + rect.width <= document.base.width() as f32
        && rect.y + rect.height <= document.base.height() as f32
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::document::{Color, Fill, RgbaImage};

    #[test]
    fn each_paste_adds_the_copied_shape_on_top_a_step_further_down_and_right() {
        let image = RgbaImage::new(100, 100, vec![0; 100 * 100 * 4]).unwrap();
        let mut history = History::new(Document::new(Arc::new(image)));
        let rect = RectF {
            x: 10.0,
            y: 10.0,
            width: 20.0,
            height: 20.0,
        };
        let style = style();
        history
            .apply(Command::Add {
                shape: Shape::Rect {
                    rect,
                    fill: Fill::Hollow,
                },
                style,
            })
            .unwrap();
        let mut copied = CopiedShape::of(&history.document().shapes()[0]);
        history.apply(copied.paste()).unwrap();
        history.apply(copied.paste()).unwrap();
        let shapes = history.document().shapes();
        assert_eq!(shapes.len(), 3);
        for (entry, x) in shapes.iter().zip([10.0, 26.0, 42.0]) {
            assert_eq!(
                entry.shape,
                Shape::Rect {
                    rect: RectF { x, y: x, ..rect },
                    fill: Fill::Hollow,
                }
            );
            assert_eq!(entry.style, style);
        }
    }

    /// The editor's way with a command while the Crop tool is picked.
    fn cropping_apply(history: &mut History, cropping: &mut Cropping, command: Command) {
        if let Some(command) = cropping.take(command, history.document()).unwrap() {
            history.apply(command).unwrap();
        }
    }

    fn crop(x: f32) -> RectF {
        RectF {
            x,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        }
    }

    #[test]
    fn a_previewed_edit_shows_its_shape_and_leaves_the_rest_as_they_are() {
        let mut history = history();
        add(&mut history, rect(0.0));
        add(&mut history, rect(10.0));
        let document = history.document();
        let first = document.shapes()[0].clone();
        let replaced = Command::Replace {
            id: first.id,
            shape: rect(30.0),
            style: first.style,
        }
        .previewed_on(document);
        assert_eq!(replaced.shapes()[0].shape, rect(30.0));
        assert_eq!(replaced.shapes()[1], document.shapes()[1]);
        let added = Command::Add {
            shape: rect(50.0),
            style: first.style,
        }
        .previewed_on(document);
        let drawn = added.shapes().last().unwrap();
        assert_eq!((added.shapes().len(), &drawn.shape), (3, &rect(50.0)));
        assert!(!document.contains(drawn.id));
        assert_eq!(&Command::SetCrop(None).previewed_on(document), document);
    }

    #[test]
    fn a_crop_drawn_with_the_crop_tool_stays_out_of_undo_and_redo_until_applied() {
        let mut history = history();
        add(&mut history, rect(0.0));
        add(&mut history, rect(10.0));
        assert!(history.undo().unwrap());
        let steps = |history: &History| (history.to_undo(), history.to_redo());
        let before = steps(&history);
        let mut cropping = Cropping::start(Tool::Pen, history.document());
        cropping_apply(
            &mut history,
            &mut cropping,
            Command::SetCrop(Some(crop(0.0))),
        );
        cropping_apply(
            &mut history,
            &mut cropping,
            Command::SetCrop(Some(crop(20.0))),
        );
        assert_eq!(steps(&history), before);
        assert_eq!(history.document().crop(), None);
        assert_eq!(cropping.shown(history.document()).crop(), Some(crop(20.0)));
        assert_eq!(cropping.back_to(), Tool::Pen);
        let outside = Command::SetCrop(Some(crop(95.0)));
        assert!(cropping.take(outside, history.document()).is_err());
    }

    #[test]
    fn an_edit_made_while_the_crop_tool_is_picked_survives_a_cancel() {
        let mut history = history();
        let id = add(&mut history, rect(0.0));
        let mut cropping = Cropping::start(Tool::Select, history.document());
        cropping_apply(
            &mut history,
            &mut cropping,
            Command::SetCrop(Some(crop(0.0))),
        );
        cropping_apply(&mut history, &mut cropping, Command::Remove(id));
        assert_eq!(history.document().shapes, []);
        assert_eq!(history.to_undo(), Some(Change::Shape(Tool::Rectangle)));
        assert_eq!(history.document().crop(), None);
    }

    #[test]
    fn apply_is_exactly_one_step_to_undo() {
        let mut history = history();
        add(&mut history, rect(0.0));
        let mut cropping = Cropping::start(Tool::Arrow, history.document());
        cropping_apply(
            &mut history,
            &mut cropping,
            Command::SetCrop(Some(crop(0.0))),
        );
        cropping_apply(
            &mut history,
            &mut cropping,
            Command::SetCrop(Some(crop(20.0))),
        );
        history
            .apply(cropping.applied(history.document()).unwrap())
            .unwrap();
        assert_eq!(history.document().crop(), Some(crop(20.0)));
        assert!(history.undo().unwrap());
        assert_eq!(history.document().crop(), None);
        assert_eq!(history.to_undo(), Some(Change::Shape(Tool::Rectangle)));
        let unchanged = Cropping::start(Tool::Arrow, history.document());
        assert_eq!(unchanged.applied(history.document()), None);
        let kept = |cropping: Cropping, x, y| {
            cropping.applied_by_double_click(history.document(), PointF { x, y })
        };
        assert!(kept(unchanged, 99.0, 49.0));
        assert!(!kept(unchanged, 101.0, 5.0));
        assert!(kept(cropping, 25.0, 5.0), "inside the draft");
        assert!(
            !kept(cropping, 5.0, 5.0),
            "inside the image, outside the draft"
        );
    }

    fn history() -> History {
        let base = RgbaImage::new(100, 50, vec![0; 100 * 50 * 4]).unwrap();
        History::new(Document::new(Arc::new(base)))
    }

    fn rect(x: f32) -> Shape {
        Shape::Rect {
            rect: RectF {
                x,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            },
            fill: Fill::Hollow,
        }
    }

    fn style() -> Style {
        Style::new(
            Color {
                r: 255,
                g: 0,
                b: 0,
                a: 255,
            },
            3.0,
        )
    }

    fn add(history: &mut History, shape: Shape) -> ShapeId {
        history
            .apply(Command::Add {
                shape,
                style: style(),
            })
            .unwrap();
        history.document().shapes().last().unwrap().id
    }

    fn xs(history: &History) -> Vec<f32> {
        history
            .document()
            .shapes()
            .iter()
            .map(|entry| match &entry.shape {
                Shape::Rect { rect, .. } => rect.x,
                other => panic!("tests add only rectangles, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn undo_then_redo_returns_to_each_state_in_turn() {
        let mut history = history();
        let empty = history.document().clone();
        add(&mut history, rect(1.0));
        let added = history.document().clone();

        assert!(history.undo().unwrap());
        assert_eq!(history.document(), &empty);
        assert!(history.redo().unwrap());
        assert_eq!(history.document(), &added);
    }

    #[test]
    fn a_restack_moves_a_shape_a_step_or_to_an_end_and_undoes_to_where_it_was() {
        let mut history = history();
        let ids: Vec<_> = [0.0, 1.0, 2.0, 3.0]
            .into_iter()
            .map(|x| add(&mut history, rect(x)))
            .collect();
        let mut restack = |index: usize, to| {
            history
                .apply(Command::Restack { id: ids[index], to })
                .unwrap();
            xs(&history)
        };
        assert_eq!(restack(1, Restack::Forward), [0.0, 2.0, 1.0, 3.0]);
        assert_eq!(restack(1, Restack::Front), [0.0, 2.0, 3.0, 1.0]);
        assert_eq!(restack(2, Restack::Backward), [2.0, 0.0, 3.0, 1.0]);
        assert_eq!(restack(1, Restack::Back), [1.0, 2.0, 0.0, 3.0]);
        assert!(history.undo().unwrap());
        assert_eq!(xs(&history), [2.0, 0.0, 3.0, 1.0]);
        assert!(history.undo().unwrap());
        assert!(history.undo().unwrap());
        assert!(history.undo().unwrap());
        assert_eq!(xs(&history), [0.0, 1.0, 2.0, 3.0]);
    }

    #[test]
    fn a_restack_that_moves_nothing_leaves_nothing_to_undo() {
        let mut history = history();
        let bottom = add(&mut history, rect(0.0));
        let top = add(&mut history, rect(1.0));
        add(&mut history, rect(2.0));
        assert!(history.undo().unwrap());
        for (id, to) in [
            (top, Restack::Forward),
            (top, Restack::Front),
            (bottom, Restack::Backward),
            (bottom, Restack::Back),
        ] {
            history.apply(Command::Restack { id, to }).unwrap();
        }
        assert_eq!(xs(&history), [0.0, 1.0]);
        assert!(
            history.redo().unwrap(),
            "the undone add can still be redone"
        );
        assert_eq!(xs(&history), [0.0, 1.0, 2.0]);
        assert!(history.undo().unwrap());
        assert!(history.undo().unwrap());
        assert_eq!(xs(&history), [0.0], "no restack was left to undo");
    }

    #[test]
    fn a_move_is_offered_only_where_it_would_move_the_shape() {
        let mut history = history();
        let bottom = add(&mut history, rect(0.0));
        let middle = add(&mut history, rect(1.0));
        let top = add(&mut history, rect(2.0));
        let document = history.document();
        let offered = |id| {
            [
                Restack::Forward,
                Restack::Front,
                Restack::Backward,
                Restack::Back,
            ]
            .map(|to| to.index(document, id))
        };
        assert_eq!(offered(bottom), [Some(1), Some(2), None, None]);
        assert_eq!(offered(middle), [Some(2), Some(2), Some(0), Some(0)]);
        assert_eq!(offered(top), [None, None, Some(1), Some(0)]);
    }

    #[test]
    fn the_next_step_to_undo_or_redo_names_what_it_changed() {
        let mut history = history();
        assert_eq!((history.to_undo(), history.to_redo()), (None, None));
        let id = add(&mut history, rect(0.0));
        let rectangle = Some(Change::Shape(Tool::Rectangle));
        assert_eq!((history.to_undo(), history.to_redo()), (rectangle, None));
        let crop = RectF {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        };
        history.apply(Command::SetCrop(Some(crop))).unwrap();
        assert_eq!(history.to_undo(), Some(Change::Crop));
        assert!(history.undo().unwrap());
        assert_eq!(
            (history.to_undo(), history.to_redo()),
            (rectangle, Some(Change::Crop))
        );
        history.apply(Command::SetDim(SpotlightDim::Dark)).unwrap();
        assert_eq!(
            (history.to_undo(), history.to_redo()),
            (Some(Change::Dim), None)
        );
        history.apply(Command::Remove(id)).unwrap();
        assert!(history.undo().unwrap());
        assert_eq!(
            history.to_redo(),
            rectangle,
            "a removal names the shape it took away"
        );
    }

    #[test]
    fn undo_is_unlimited() {
        let mut history = history();
        for step in 0..1000_u16 {
            add(&mut history, rect(f32::from(step)));
        }
        for _ in 0..1000 {
            assert!(history.undo().unwrap());
        }
        assert_eq!(history.document().shapes(), []);
        assert!(!history.undo().unwrap());
    }

    #[test]
    fn undoing_a_removal_puts_the_shape_back_at_its_stacking_position() {
        let mut history = history();
        add(&mut history, rect(1.0));
        let middle = add(&mut history, rect(2.0));
        add(&mut history, rect(3.0));

        history.apply(Command::Remove(middle)).unwrap();
        assert_eq!(xs(&history), [1.0, 3.0]);
        history.undo().unwrap();
        assert_eq!(xs(&history), [1.0, 2.0, 3.0]);
    }

    #[test]
    fn undoing_a_replace_restores_the_previous_shape_in_place() {
        let mut history = history();
        let first = add(&mut history, rect(1.0));
        add(&mut history, rect(2.0));

        history
            .apply(Command::Replace {
                id: first,
                shape: rect(9.0),
                style: style(),
            })
            .unwrap();
        assert_eq!(xs(&history), [9.0, 2.0]);
        history.undo().unwrap();
        assert_eq!(xs(&history), [1.0, 2.0]);
    }

    #[test]
    fn undoing_a_crop_restores_the_previous_crop() {
        let mut history = history();
        let crop = RectF {
            x: 10.0,
            y: 10.0,
            width: 20.0,
            height: 20.0,
        };
        history.apply(Command::SetCrop(Some(crop))).unwrap();
        assert_eq!(history.document().crop(), Some(crop));
        history.undo().unwrap();
        assert_eq!(history.document().crop(), None);
    }

    #[test]
    fn a_new_edit_discards_the_edits_to_redo() {
        let mut history = history();
        add(&mut history, rect(1.0));
        history.undo().unwrap();
        add(&mut history, rect(2.0));

        assert!(!history.redo().unwrap());
        assert_eq!(xs(&history), [2.0]);
    }

    #[test]
    fn an_added_shape_never_reuses_an_undone_shapes_id() {
        let mut history = history();
        let undone = add(&mut history, rect(1.0));
        history.undo().unwrap();
        let added = add(&mut history, rect(2.0));

        assert_ne!(undone, added);
    }

    #[test]
    fn a_command_on_an_unknown_shape_changes_nothing() {
        let mut history = history();
        let id = add(&mut history, rect(1.0));
        history.undo().unwrap();
        let before = history.document().clone();

        assert_eq!(
            history.apply(Command::Remove(id)),
            Err(CommandError::UnknownShape(id))
        );
        assert_eq!(history.document(), &before);
        assert!(
            history.redo().unwrap(),
            "a failed command keeps the edits to redo"
        );
    }

    #[test]
    fn a_crop_must_be_a_non_empty_area_inside_the_image() {
        let mut history = history();
        let outside = [
            (-1.0, 0.0, 10.0, 10.0),
            (0.0, 0.0, 101.0, 10.0),
            (0.0, 45.0, 10.0, 10.0),
            (5.0, 5.0, 0.0, 10.0),
            (5.0, 5.0, 10.0, -1.0),
            (f32::NAN, 0.0, 10.0, 10.0),
        ];
        for (x, y, width, height) in outside {
            let crop = RectF {
                x,
                y,
                width,
                height,
            };
            assert!(
                matches!(
                    history.apply(Command::SetCrop(Some(crop))),
                    Err(CommandError::CropOutsideImage(_))
                ),
                "{crop:?} was accepted"
            );
        }
        assert_eq!(history.document().crop(), None);
    }

    #[test]
    fn history_of_a_document_with_shapes_issues_fresh_ids() {
        let mut first = history();
        let existing = add(&mut first, rect(1.0));
        let mut second = History::new(first.document().clone());

        assert_ne!(add(&mut second, rect(2.0)), existing);
    }

    #[test]
    fn an_undone_add_leaves_no_shape_with_its_id_and_redo_brings_it_back() {
        let mut history = history();
        let id = add(&mut history, rect(1.0));
        assert!(history.document().contains(id));
        assert_eq!(history.undo(), Ok(true));
        assert!(!history.document().contains(id));
        assert_eq!(history.redo(), Ok(true));
        assert!(history.document().contains(id));
    }

    #[test]
    fn the_spotlight_dim_starts_at_60_percent_and_setting_it_is_an_edit_to_undo() {
        let mut history = history();
        assert_eq!(history.document().dim(), SpotlightDim::Medium);
        assert_eq!(
            SpotlightDim::Medium.color().a,
            153,
            "the original spotlight dim"
        );
        history.apply(Command::SetDim(SpotlightDim::Dark)).unwrap();
        assert_eq!(history.document().dim(), SpotlightDim::Dark);
        assert_eq!(history.to_undo(), Some(Change::Dim));
        assert_eq!(history.undo(), Ok(true));
        assert_eq!(history.document().dim(), SpotlightDim::Medium);
    }
}
