use super::*;
pub enum Dependency {
    Causal,
    RightKeys(u16),
    WholeComposition,
}
pub enum StateLaw {
    Finite { schema: StateSchemaId },
    ExactPrefix,
    UniquePath,
}
/// Graph units per personal profile point. The asset's LM scale is independent.
pub struct ScoreScale(pub i32);
pub struct WorkLimits {
    pub columns: u32,
    pub edges: u32,
    pub states: u32,
}
pub struct Contract {
    pub dependency: Dependency,
    pub law: StateLaw,
    pub scale: ScoreScale,
    pub tokenizer: Digest,
    pub feature_schema: Digest,
    pub limits: WorkLimits,
    pub calibration: Digest,
}
pub struct Parts {
    pub channel: i32,
    pub local: i32,
    pub learned: i32,
    pub personal: i32,
}
/// Small causal state carried by a path between columns.
///
/// The statistical brain ignores it. Path brains use it as an explicit finite
/// state instead of smuggling history through a global cache. Keeping this
/// value in the path is what makes fast and cold evaluation observe the same
/// model state.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct BrainState {
    pub state: u32,
}
pub struct Next {
    pub state: StateRef,
    pub brain_state: BrainState,
    pub delta: Parts,
    pub keep_hint: i32,
}
pub struct Finish {
    pub terminal: i32,
    pub estimate: Option<Estimate>,
    pub reason: Reason,
}
pub struct EncodeCache(pub Vec<u8>);
pub struct Prepared(pub Vec<u8>);
pub type ProposalSink = Vec<Edge>;
pub struct ParentEdge {
    pub parent: StateRef,
    pub brain_state: BrainState,
    pub edge: Edge,
}
pub struct Terminal {
    pub text: TextId,
    pub bucket: BucketId,
    pub complete: bool,
    pub continuable: bool,
    pub state: StateRef,
    pub cut: RawPos,
}
pub trait Brain {
    fn contract(&self) -> Contract;
    fn prepare(&self, q: &Query, cache: &mut EncodeCache) -> Prepared;
    fn initial_state(&self, _q: &Query) -> BrainState {
        BrainState::default()
    }
    fn propose(&self, p: &Prepared, loc: RawRange, out: &mut ProposalSink);
    fn advance_batch(&self, p: &Prepared, legal: &[ParentEdge], out: &mut [Next]);
    fn finish_batch(&self, p: &Prepared, ends: &[Terminal], out: &mut [Finish]);
}
pub type ReadingQuery<'a> = Query<'a>;
pub struct ScanLimit(pub u32);
pub struct SlicePage {
    pub items: FrozenPage,
    pub next: Option<Cursor>,
    pub scanned: u32,
}
impl SlicePage {
    /// Freeze the continuation together with the actions that will be published.
    /// Filtering a scan down to zero actions must not end the traversal.
    pub fn into_page(mut self) -> FrozenPage {
        self.items.next = self.next;
        self.items
    }
}
pub trait ReadingIndex {
    fn enumerate(&self, q: &ReadingQuery, after: Option<Cursor>, work: ScanLimit) -> SlicePage;
}
pub struct Scratch(pub Vec<u8>);
pub struct Frontier {
    pub stamp: InputStamp,
    pub states: Vec<StateRef>,
}
pub type Draft = FrozenPage;
pub trait Solver {
    fn solve(&self, q: Query, scratch: &mut Scratch, reuse: Option<&mut Frontier>) -> Draft;
}
