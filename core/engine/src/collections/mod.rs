//! Typed collections on the V2 page-WAL store. No JSON text is persisted.
//! Keys and immutable layouts are documented in docs/core/COLLECTIONS.md; the
//! storage path, its limits and its deviations in docs/core/V2_COLLECTION_INTEGRATION.md.
use crate::collection_backend::{check_config, check_limits, Backend};
use crate::pagewal::PageWalStore;
use crate::{decode_dense_v3, encode_dense_v3, Kind, Layout};
use kernel::{btree::RangeIter, limits::ResourceLimits, store::Config};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug)]
pub enum Error {
    InvalidInput(String),
    NotFound(&'static str),
    AlreadyExists,
    ReadOnly,
    Failed,
    Corrupt(String),
    /// A format, policy or configuration this binary does not implement.
    /// Raised before any byte of the source changes.
    Unsupported(String),
    /// The caller's cancellation callback stopped a bounded exact query.
    Cancelled,
    /// A bounded walk exceeded a NAMED budget. The same three fields
    /// `crate::query::QueryError::BudgetExceeded` carries, so an atomic that
    /// runs query machinery under the hood (the traversal's node gate,
    /// `docs/core/GRAPH_CONTRACT.md` §4.3) reports the resource machine-readably
    /// instead of flattening it into prose. `From<Error> for QueryError`
    /// carries it back the other way unchanged.
    BudgetExceeded {
        resource: crate::query::WorkResource,
        limit: u64,
        attempted: u64,
    },
    Kernel(kernel::Error),
    /// A write the data refuses, with PostgreSQL's SQLSTATE for it:
    /// `23505` (unique_violation) for a key that is already taken, `23503`
    /// (foreign_key_violation) for an edge whose end names no row
    /// (`docs/core/EDGE_TABLES.md` §4). Raised before anything is written.
    Constraint {
        sqlstate: &'static str,
        message: String,
    },
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}
impl From<kernel::Error> for Error {
    fn from(e: kernel::Error) -> Self {
        // A disk-format refusal is not a kernel accident to be wrapped: it is
        // exactly what `Unsupported` names -- a format this binary does not
        // implement, raised before any byte of the source changed. The
        // sentence itself is written once, in `kernel::Error`'s `Display`.
        if matches!(e, kernel::Error::UnsupportedFormat { .. }) {
            return Self::Unsupported(e.to_string());
        }
        Self::Kernel(e)
    }
}
/// The other direction of `From<Error> for QueryError`, for an atomic that
/// runs query machinery under the hood and reports in this crate's own error:
/// a cancellation stays a cancellation and a named budget keeps its three
/// fields, so nothing is flattened into prose on the way back.
impl From<crate::query::QueryError> for Error {
    fn from(value: crate::query::QueryError) -> Self {
        match value {
            crate::query::QueryError::Database(error) => error,
            crate::query::QueryError::Cancelled => Self::Cancelled,
            crate::query::QueryError::BudgetExceeded {
                resource,
                limit,
                attempted,
            } => Self::BudgetExceeded {
                resource,
                limit,
                attempted,
            },
        }
    }
}
pub type Result<T> = std::result::Result<T, Error>;
pub(crate) fn invalid(e: impl fmt::Display) -> Error {
    Error::InvalidInput(e.to_string())
}
/// An edge table holds edges, never a row (`docs/core/EDGE_TABLES.md` §1.3).
fn refuse_row_in_edge_table(c: &Catalog) -> Result<()> {
    if c.edge.is_some() {
        return Err(invalid(format!(
            "`{}` is an edge table: it holds edges, written with `INSERT INTO {}`, never a row",
            c.name, c.name
        )));
    }
    Ok(())
}
pub(crate) fn corrupt(e: impl fmt::Display) -> Error {
    Error::Corrupt(e.to_string())
}
pub(crate) const KEY_FIELD: &str = "__e4_key";
const CREATED: &str = "_created_unix";
const UPDATED: &str = "_updated_unix";
pub(crate) const PAD: usize = 2081;
const HEADER_MAGIC: &[u8; 8] = b"E4COLL1\0";
const INDEX_HEADER_MAGIC: &[u8; 8] = b"E4COLL2\0";
pub(crate) mod catalog;
pub(crate) mod column_rules;
pub(crate) mod drop_collection;
pub(crate) mod row_count;
pub(crate) mod register_catalog;
pub(crate) mod columns;
pub(crate) use columns::retired_name as retired_column_name;
mod write_set;
pub mod rebuild;
pub mod upgrade;
mod sort;
pub mod verification;
// The index families and the query engine live in `crate::index` and
// `crate::query`; every name this module has ever exported still leaves the
// crate through `sekejap_core::collections`.
pub use crate::index::graph::{
    BfsRequest, Cmp, Direction, Edge, EdgeBudget, EdgeId, EdgeKey, EdgePredicate, EdgeRef,
    EdgeShape, EdgeTypeId, GraphContextId, NeighborRequest, NewEdge, TraversalNode,
    TraversalResult, EDGE_ID_FEATURE,
};
pub use crate::index::graph::property_graph::{
    GraphElement, GraphMembership, BASE_GRAPH, PROPERTY_GRAPH_FEATURE,
};
pub use crate::index::graph::edge_table::{
    EdgeBinding, EdgeTable, EdgeTableRow, OnConflict, EDGE_TABLE_FEATURE, FOREIGN_KEY_VIOLATION,
    NOT_NULL_VIOLATION, UNIQUE_VIOLATION,
};
pub use crate::index::graph::adjacency::{AdjacencyCursor, AdjacentEdge, PausedAdjacency, Posting};
pub use crate::index::graph::endpoints::{EndpointProgress, ENDPOINT_FEATURE};
pub use crate::index::spatial::point::{SpatialCandidates, SpatialHit};
pub use crate::index::text::fuzzy::SearchExpansion;
pub use crate::index::text::{trigram_pieces, TextCandidates, TextHit, TextMatch, TRIGRAM_FEATURE};
pub use crate::index::vector::exact::{vector_distance, VectorCandidates, VectorHit, VectorMetric};
pub use crate::index::vector::quantized::{
    ApproxVectorMethod, ApproxVectorResult, QuantizedVectorCandidates,
};
/// The vamana graph family's declared shape, named once so a test, a
/// capacity table and a fixture cannot disagree with the engine about it.
pub use crate::index::vector::graph::{
    ALPHA_HUNDREDTHS as VAMANA_ALPHA_HUNDREDTHS, BUILD_SEARCH_LIST as VAMANA_BUILD_SEARCH_LIST,
    DEGREE as VAMANA_DEGREE, GRAPH_VERSION as VAMANA_GRAPH_VERSION, MAX_DEGREE as VAMANA_MAX_DEGREE,
    VAMANA_ADJACENCY, VAMANA_ENTRY, VAMANA_FEATURE,
};
pub use crate::query::{
    AggValue, Accumulator, AggregateFn, AggregateInput, AggregatePlanDescription, AggregateRequest,
    AggregateShape, CountSource, GroupCmp, GroupKey, GroupOrder, GroupPage, GroupPredicate, GroupRow,
    PreparedAggregate,
};
/// The stated charge interval between two reads of the wall clock when a
/// [`QueryBudget::deadline`] is set (`docs/dist/OPS_CONTRACT.md` §3). Public
/// so the layer that sets a statement timeout, and the test that measures
/// one, can name the number instead of assuming it.
pub use crate::query::DEADLINE_POLL_CHARGES;
pub use crate::query::MAX_FILTERS as MAX_QUERY_FILTERS;
pub use crate::query::{
    ApproximationDiagnostics, CandidateDriver, FilterAnswer, FilterPlan, Geom, GeometryFilter,
    OrderValue, OwnedScalarValue, PointFilter, PreparedQuery, ProjectedValue, Projection,
    QueryBudget, QueryDriver, QueryError, QueryFilter, QueryOrder, QueryPage, QueryPlanDescription,
    QueryRequest, QueryResult, QueryRow, QueryWork, ScalarFilter, ScalarValue, ScoreExpr,
    SortDirection, SortKey, SortValue, WorkResource,
};
pub use catalog::{
    create_index_trees, set_create_index_trees, IndexExpr, IndexFamily, IndexId, IndexInfo,
    IndexState, JSON_EXPRESSION_FEATURE,
    IndexTree, ScalarPredicate, TextAnalyzer, MAX_INDEXES,
};
pub use column_rules::{
    ColumnRule, DefaultValue, COLUMN_RULES_FEATURE, CONSTANT_DEFAULT_FEATURE, FK_CONSTRAINT_FEATURE,
};
pub use drop_collection::{DropMode, DropPhase, DropProgress, DropState, MAX_DROP_BATCH};
pub use row_count::{RowCountProgress, RowCountRecord, ROW_COUNT_FEATURE};
pub use write_set::{
    DeleteMode, PatchValue, UpdatePatch, WriteAction, WriteProgress, WriteRequest,
    MAX_PATCH_COLUMNS, MAX_WRITE_BATCH, RESTRICT_ROW_PROBE_SEEKS,
};
pub use crate::query::WriteCursor;
/// The GQL profile's binding values and budgets (`docs/lang/GQL_PROFILE_DESIGN.md`).
pub use crate::query::gql;
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct IndexHeader {
    pub(crate) features: u64,
    pub(crate) next: u64,
    pub(crate) count: u32,
}
const CATALOG_MAGIC: &[u8; 8] = b"E4CAT01\0";
const COUNTER_MAGIC: &[u8; 8] = b"E4SEQ01\0";
/// Header payload: next collection, next layout (8 bytes, every ordinary
/// database, byte-identical to the inherited encoding), optionally followed
/// by the kernel's 56-byte `E4LIMIT1` policy record (only databases created
/// through `create_limited`). Other lengths are refused before any write.
const HEADER_PLAIN: usize = 8;
const HEADER_LIMITED: usize = 8 + 56;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CollectionId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct EntityId {
    pub collection: CollectionId,
    pub sequence: u64,
}
impl EntityId {
    /// The identity a row carries when it is NOT a stored row: a row of a
    /// derived relation (a group, a catalog row, a `GRAPH_TABLE` result)
    /// has no single owner, but the published row types
    /// require an id. No stored row can carry this one, because collection
    /// ids are allocated from 1 and verification refuses collection 0.
    ///
    /// Callers test for it with `owner()` on `sekejap_lang::SqlRow` and
    /// `sekejap::Row`, which answer `None` for this value.
    pub const NO_OWNER: EntityId = EntityId {
        collection: CollectionId(0),
        sequence: u64::MAX,
    };
}
#[derive(Clone, Debug, PartialEq)]
pub struct Entity {
    pub id: EntityId,
    pub key: String,
    pub document: Value,
}
pub(crate) type VectorCells = Vec<(usize, Vec<u8>)>;
struct LoadedEntity {
    entity: Entity,
    vectors: VectorCells,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct CollectionOptions {
    pub timestamps: bool,
}
#[derive(Clone, Debug)]
pub struct CollectionInfo {
    pub id: CollectionId,
    pub name: String,
    pub layout: Layout,
    pub timestamps: bool,
    /// The DECLARED SQL type of a field whose spelling the `Kind` does not
    /// carry, as `(field, declared)` pairs in layout order.
    ///
    /// `TIMESTAMPTZ` and `DATE` are both `Kind::Int` -- UTC microseconds,
    /// `docs/lang/QL_CONTRACT.md` §5 deviation 8 -- so the `Kind` alone cannot say
    /// which a column is, and printing a stored integer back as an ISO string
    /// needs to know. Empty for every collection created before the pairs
    /// were recorded and for every collection created through the untyped
    /// `create_collection`.
    pub declared: Vec<(String, String)>,
    /// The COLUMN RULES of this collection, as `(field, rule)` pairs: a
    /// `DEFAULT` generator, a `NOT NULL` flag, or both. See the
    /// [`column_rules`] module. Empty for every collection that declares
    /// none, which is every collection written before the slot existed.
    pub rules: Vec<(String, ColumnRule)>,
    /// The schema the collection belongs to: `public` unless it was created
    /// in a named one ([`Database::create_collection_in`]).
    pub schema: String,
    /// How the table's key is declared: the named PRIMARY KEY column, the
    /// key's DEFAULT generator, or both. `None` for a table that declares
    /// neither (`_key TEXT PRIMARY KEY` with no default), which is every
    /// table created before the record existed.
    pub key: Option<KeySpec>,
}
/// How a table's external key is declared (`CREATE TABLE ... PRIMARY KEY
/// [DEFAULT ...]`): which column carries it, and what mints it when an INSERT
/// leaves it out. Recorded behind catalog flag bit 6 ([`CATALOG_KEY`]) and
/// [`KEY_SPEC_FEATURE`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeySpec {
    /// The declared column that supplies the key; `None` is `_key` itself.
    pub column: Option<String>,
    /// `DEFAULT ulid()` / `uuid4()` / `uuid5(...)` on the key.
    pub default: Option<DefaultValue>,
}
pub trait Clock: Send + Sync {
    fn unix_seconds(&self) -> i64;
    /// The same instant in UTC MICROSECONDS, the encoding a stored
    /// TIMESTAMPTZ uses (`docs/lang/QL_CONTRACT.md` §5 deviation 8) and what
    /// `DEFAULT now()` fills. The default body is the seconds reading scaled,
    /// so a clock written before this method still answers; the system clock
    /// below overrides it with the resolution it actually has.
    fn unix_micros(&self) -> i64 {
        self.unix_seconds().saturating_mul(1_000_000)
    }
}
struct SystemClock;
impl Clock for SystemClock {
    fn unix_micros(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
    }
    fn unix_seconds(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs().min(i64::MAX as u64) as i64)
    }
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Catalog {
    pub(crate) id: CollectionId,
    pub(crate) name: String,
    pub(crate) layout: u32,
    timestamps: bool,
    /// See [`CollectionInfo::declared`]. Recorded behind flag bit 2 of the
    /// catalog packet, which every binary that predates it refuses.
    pub(crate) declared: Vec<(String, String)>,
    /// See [`CollectionInfo::rules`]. Recorded behind flag bit 3 of the same
    /// frozen flags byte, behind `COLUMN_RULES_FEATURE` at admission.
    pub(crate) rules: Vec<(String, ColumnRule)>,
    /// The named schema this collection belongs to; `None` is `public`.
    /// Recorded behind flag bit 4 ([`CATALOG_SCHEMA`]), behind
    /// [`SCHEMA_FEATURE`] at admission.
    pub(crate) schema: Option<String>,
    /// `Some` for an EDGE TABLE (`docs/core/EDGE_TABLES.md`): its
    /// `REFERENCES` columns, its key and, once a property graph declared it,
    /// its binding. Recorded behind flag bit 5 ([`CATALOG_EDGE`]), behind
    /// `EDGE_TABLE_FEATURE` at admission.
    pub(crate) edge: Option<crate::index::graph::edge_table::EdgeTableRecord>,
    /// See [`CollectionInfo::key`]. Behind flag bit 6 ([`CATALOG_KEY`]).
    pub(crate) key: Option<KeySpec>,
    /// The property graphs this table is an element of
    /// (`index/graph/property_graph.rs`). Behind flag bit 7
    /// ([`CATALOG_GRAPHS`]), behind `PROPERTY_GRAPH_FEATURE` at admission.
    pub(crate) graphs: Vec<crate::index::graph::property_graph::GraphMembership>,
    /// `Some` exactly while `begin_drop_collection` has published a DROPPING
    /// mark that `drop_collection_step` has not yet finished. It is the
    /// committed cursor of the drop: the phase it reached and how many
    /// entries it has removed. See `drop_collection.rs`.
    pub(crate) drop: Option<DropState>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HeaderInfo {
    pub(crate) next_collection: u32,
    pub(crate) next_layout: u32,
    pub(crate) limits: Option<ResourceLimits>,
    pub(crate) indexes: Option<IndexHeader>,
}
// E3 db.rs MembershipBatch uses the same fixed one-collection accumulator:
// switching collections flushes it; memory never grows with collection count.
struct Sequence {
    collection: CollectionId,
    next: u64,
    /// On a Register file: the bound written to the table's `NEXT`, so ids
    /// below it may be handed out without a write (a block of
    /// [`ROW_ID_BLOCK`]); `dirty` when this transaction raised it.
    reserved: u64,
    dirty: bool,
}
/// On a Register file the row sequence is reserved in blocks, as a
/// PostgreSQL sequence caches values: `NEXT` is written once per block rather
/// than in every commit, so a commit that inserts rows writes no counter
/// most of the time. An id is still never handed out twice; a crash or a
/// rollback can only leave a gap.
pub(crate) const ROW_ID_BLOCK: u64 = 1024;
pub struct Database {
    store: Backend,
    path: PathBuf,
    read_only: bool,
    failed: bool,
    sequence: Option<Sequence>,
    catalog_cache: RefCell<Option<Catalog>>,
    /// Which edge types an edge table owns, built on the first untyped edge
    /// write of a file that declares `EDGE_TABLE_FEATURE` and dropped on a
    /// binding or a rollback (`index/graph/edge_table.rs`).
    pub(crate) bound_edge_types: RefCell<Option<BTreeMap<EdgeTypeId, CollectionId>>>,
    /// The edge types whose stored property tokens differ from their
    /// columns' names (a renamed or retired column); see `columns::BagMap`.
    pub(crate) bag_maps: RefCell<Option<BTreeMap<EdgeTypeId, Option<Arc<columns::BagMap>>>>>,
    /// Where the running drop of a bound edge table stopped walking edges
    /// (`drop_collection.rs`); forgotten on rollback, which only costs a
    /// walk from the start.
    pub(crate) edge_drop_cursor: Option<Vec<u8>>,
    /// On a Register file: per table, the next row id and the reserved
    /// bound as of the last COMMIT (`ROW_ID_BLOCK`), so the ids a rolled-back
    /// transaction handed out are handed out again, as they always were.
    row_id_blocks: BTreeMap<CollectionId, (u64, u64)>,
    /// The same for tables this transaction left mid-way (a flush on
    /// switching tables): merged into `row_id_blocks` by `commit`, dropped
    /// by `rollback`, so no bound the file does not hold is ever trusted.
    row_id_pending: BTreeMap<CollectionId, (u64, u64)>,
    /// The same for the edge-id allocator.
    pub(crate) edge_id_block: Option<(u64, u64)>,
    layout_cache: RefCell<Option<Arc<Layout>>>,
    clock: Arc<dyn Clock>,
    pub(crate) limits: Option<ResourceLimits>,
    pub(crate) index_header: Option<IndexHeader>,
    /// The Register and Anchor when this is a Register file
    /// (`docs/core/SUPPORTIVE.md`); `None` for a 0.18-format file.
    pub(crate) supportive: Option<crate::supportive::header::Supportive>,
    /// The graph dictionary header, cached. It is three replica reads, it is
    /// read once per relationship written, and this handle is the only thing
    /// that can change it, so re-reading it per edge is three descents bought
    /// for nothing.
    pub(crate) graph_header_cache: Cell<Option<crate::index::graph::GraphHeader>>,
    /// Index descriptors this handle has already read, by id.
    ///
    /// `index_info` is four B-tree point-gets -- one registry probe and three
    /// descriptor replicas -- and a query pays it once per index it names,
    /// before it has looked at a single row. Measured on the 20,000-row
    /// fixture: preparing a query with ONE scalar index cost 5.5 us against
    /// 0.38 us for the same query with no index, so 5.1 us of a 8.1 us
    /// empty-result query was descriptor reads.
    ///
    /// INVALIDATION. The cache is per handle and lives only as long as the
    /// handle, so it cannot survive a reopen, and a snapshot handle opens its
    /// own. Within a handle it is emptied by [`Database::writer`] -- the one
    /// gate every mutation passes through, including the descriptor rewrites
    /// that an index build, a tree-root move, a create and a drop all perform
    /// -- and by [`Database::rollback`], which re-reads the durable files.
    /// Nothing else can change a descriptor under a live handle: the store is
    /// held exclusively, which is the same argument `graph_header_cache`
    /// above rests on.
    index_cache: RefCell<Vec<(catalog::IndexId, catalog::IndexInfo)>>,
    /// What this handle has read about each text index in the runs form
    /// (`index::text::runs::view`). Emptied wherever `index_cache` is.
    pub(crate) text_runs_cache:
        RefCell<Vec<(catalog::IndexId, Option<std::sync::Arc<crate::index::text::runs::Cached>>)>>,
    /// See `Database::set_text_index_form`.
    pub(crate) text_form: Option<bool>,
    /// One collection's index descriptors, kept for the length of a RUN of
    /// writes rather than re-read per row.
    ///
    /// `maintain_indexes` needs the whole list, not one descriptor, and it
    /// needs it for EVERY row written. Reading it costs the collection's
    /// catalog record, a range over that collection's registry entries and
    /// then four B-tree point-gets per index (the registry probe and the
    /// descriptor replicas). Measured on a 1,000-row load into a collection
    /// with a live exact and a live quantized vector index (32 lanes), that
    /// list was 10.1 ms of the 30.1 ms the whole load cost -- 34% of a
    /// vector write spent re-reading descriptors that no row write changes.
    ///
    /// INVALIDATION is a GENERATION, not a hook list: every write that can
    /// change a descriptor or the registry calls
    /// [`Database::index_descriptors_changed`], which bumps the counter, and
    /// a cached list is used only while the counter still reads what it read
    /// when the list was taken. `save_index` is one such writer (so an index
    /// create, a build step and a tree-root move all invalidate), the index
    /// drop is another, the collection drop's registry sweep is a third, and
    /// `rollback` re-reads the durable files. A debug build CHECKS the rule
    /// instead of trusting it: `maintain_indexes` compares the cached list
    /// against a fresh read on every row under `debug_assertions`, so the
    /// whole test suite is the proof that no fourth writer exists.
    index_list_cache: RefCell<Option<(CollectionId, u64, Vec<catalog::IndexInfo>)>>,
    /// Bumped by every descriptor or registry write; see `index_list_cache`.
    index_list_generation: Cell<u64>,
    /// Identities this handle allocated since it opened, one entry per
    /// collection. Sequences are dense, monotonic and never reused (D13) and
    /// the allocator counter rides the commit, so a sequence handed out after
    /// open did not exist in any committed state: its row was written here,
    /// and no edge on disk can name it. That makes both the endpoint
    /// existence read and the forward/reverse probe before writing an edge on
    /// such an endpoint provably pointless -- the read-before-write D10
    /// forbids.
    ///
    /// This is a RANGE per collection, not a list of identities. A list has a
    /// bound, and past that bound the proof lapses and every write pays the
    /// four descents again -- a per-edge cost that grows with how much was
    /// loaded first, which is the shape the 1M multimodel run was paying.
    allocated: BTreeMap<CollectionId, Allocated>,
    /// Whether scalar and spatial indexes created through this handle get
    /// their own B-tree. Copied from the process-wide default at open/create.
    create_index_trees: bool,
    /// Whether the open transaction holds work the CALLER asked for, as
    /// opposed to work the engine did on the caller's behalf.
    ///
    /// A late build may have to roll back -- an allowance refusal is how it
    /// finds the transaction size the page-WAL admits -- and `rollback`
    /// discards everything uncommitted, not the build's share of it. Two
    /// different things can be sitting in that transaction:
    ///
    /// * INDEX CATALOG work: this index's own CREATE, or the READY flip of a
    ///   build the caller ran a moment ago and has not committed yet. Rolling
    ///   that away is how a refused build used to LOSE the index it was
    ///   building (`index_info` then answered `NotFound("index")`). The build
    ///   commits it before it starts -- it is the engine's own work, and
    ///   committing a finished index or a fresh empty one changes nothing a
    ///   reader can object to.
    /// * USER writes: rows, edges, collections, graph metadata. Committing
    ///   those decides something that is not the engine's to decide, and
    ///   discarding them is worse. The build refuses instead and says so.
    ///
    /// This flag is what tells the two apart. It is set by every public write
    /// entry point and cleared by `commit` and `rollback`; the engine's own
    /// index create/build/drop steps deliberately do not set it, which is what
    /// lets `create A, build A, create B, build B, commit` work -- a
    /// reasonable caller pattern that a plain "is the handle dirty" test
    /// refuses on the second build.
    user_writes_pending: bool,
    /// How many `begin_bulk` scopes are open on this handle
    /// (`docs/dist/OPS_CONTRACT.md` §7). Zero is the ordinary state. A put
    /// inside a scope is an ordinary put; the counter changes nothing about
    /// what is written, only WHO calls `commit`: the OUTERMOST `end_bulk`,
    /// once, instead of the caller after every write.
    bulk_depth: u32,
    /// The uncommitted row-count arithmetic of the open transaction, one
    /// entry per collection this transaction has touched. Read once per
    /// collection per transaction, written once per collection at commit,
    /// discarded by a rollback. See `row_count.rs`.
    row_counts: row_count::PendingCounts,
    /// Where a bounded [`Database::backfill_row_counts`] has got to. It lives
    /// on the handle for the same reason the sequence does: the handle is the
    /// only thing that can move it.
    row_count_backfill: Option<row_count::Backfill>,
    /// The one collection whose descriptor carries a DROPPING mark, if any.
    ///
    /// Read at open and after a rollback, and only when the collection header
    /// declares `DROP_FEATURE`; a database with no drop in flight never pays
    /// the scan. It is held on the handle so the hot paths that must refuse a
    /// dropping collection -- the graph endpoint check on every edge written
    /// -- can do it with an `Option` comparison rather than three descriptor
    /// reads per endpoint.
    pub(crate) dropping: Option<CollectionId>,
    /// Whether this handle's writes maintain the ENDPOINT SETS
    /// (`src/index/graph/endpoints.rs`), once asked.
    ///
    /// `Some(true)` is "the file declares `ENDPOINT_FEATURE`, or it held no
    /// edge at all when the first one was written and now does"; `Some(false)`
    /// is "this file's edges PREDATE the sets, so a set built from here on
    /// would be incomplete and must not be believed". `None` is "not asked
    /// yet". It is a cache of one range seek over the edge keyspace, taken at
  	/// most once per handle while the bit is clear, and `rollback` clears it
    /// because a rollback re-reads the durable header the answer rests on.
    pub(crate) endpoint_state: Cell<Option<bool>>,
    /// Where `backfill_endpoint_sets` resumes: the first edge key the next
    /// call reads. `None` is "from the start", which is also where a reopen
    /// puts it -- the pass is idempotent, so a lost cursor costs a re-walk
    /// and nothing else.
    pub(crate) endpoint_backfill_at: Option<Vec<u8>>,
    pub(crate) endpoint_backfill_seen: u64,
    pub(crate) endpoint_backfill_written: u64,
    /// The edge-id allocator (`src/index/graph/mod.rs`, tag `0x09`) as this
    /// transaction sees it: `None` until the first `create_edge` reads it,
    /// then the next id to hand out. `edge_id_dirty` says it moved and must
    /// be written by `commit`, in the same transaction as the ids it
    /// counted -- once per commit, not once per edge, the shape the entity
    /// sequence already has. `rollback` forgets both.
    pub(crate) edge_id_next: Option<u64>,
    pub(crate) edge_id_dirty: bool,
    /// Endpoint keys this OPEN TRANSACTION has already put.
    ///
    /// The same saving `link_many` gets inside one batch, for the one-edge-
    /// at-a-time path: a corpus that writes three edges out of one row files
    /// that row's outgoing key once instead of three times, and a row that is
    /// the destination of several edges in one transaction files its incoming
    /// key once. Putting a key that is already in this transaction changes
    /// nothing, so skipping the put is free; the entry is dropped when the
    /// key is DELETED in the same transaction, and the whole set is cleared
    /// by a commit and by a rollback, so it never outlives the transaction it
    /// describes.
    ///
    /// SACRIFICE (Law 4): it is bounded at [`ENDPOINT_MEMO`] entries. Past
    /// that the memo stops growing and the extra puts come back -- which is
    /// the behaviour with no memo at all, so it is never worse.
    pub(crate) endpoint_written: BTreeSet<Vec<u8>>,
    /// How this handle's owner gives back a reader slot of its own so a fold
    /// can run (see [`Database::set_fold_release`]). `None` for a handle
    /// nobody else reads through.
    fold_release: Option<FoldRelease>,
}

/// Called by a long bounded operation, between two of its committed steps,
/// when the log is due a fold: the owner of the handle lets go of any reader
/// slot it holds on this database, so the checkpoint that follows can run.
pub type FoldRelease = Arc<dyn Fn() + Send + Sync>;

/// Endpoint keys one transaction remembers having written. 8,192 keys is
/// ~200 KiB and covers a commit window far larger than the 256-row batch
/// every loader here uses.
pub(crate) const ENDPOINT_MEMO: usize = 8192;

/// One collection's worth of identities this handle handed out.
///
/// `live_from..next` is the range it allocated and has not given up on;
/// `deleted` names the ones inside that range it has since removed. A row is
/// provably live when it is in the range and not in that set.
struct Allocated {
    /// Lowest sequence still provable. It only ever rises, and only when
    /// `deleted` runs out of room.
    live_from: u64,
    /// One past the highest sequence handed out. An identity at or above this
    /// was never allocated, so the range says nothing about it.
    next: u64,
    /// Handle-allocated identities deleted since, named one by one while they
    /// fit.
    deleted: BTreeSet<u64>,
}

/// Deleted identities named individually, per collection.
///
/// SACRIFICE (Law 4): past this many deletes in one collection the handle
/// stops naming them and raises `live_from` above the highest instead, which
/// costs every older row the cheap path. It is the cost this code used to pay
/// unconditionally, so the fallback is never worse than the behaviour it
/// replaces, and it is what keeps the structure's RAM bounded (~3 MiB at the
/// bound, against ~4 MiB for the identity list it replaces) and proportional
/// to change rather than to the store.
const DELETED_IDENTITIES: usize = 1 << 17;

pub(crate) fn ordered(n: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(9);
    ordered_into(&mut key, n);
    key
}
/// The same frozen encoding, appended to a buffer the caller reuses. A late
/// build writes one of these per posting; allocating a `Vec` for each is a
/// per-row cost with nothing to show for it.
pub(crate) fn ordered_into(out: &mut Vec<u8>, n: u64) {
    let bytes = n.to_be_bytes();
    let start = bytes.iter().position(|b| *b != 0).unwrap_or(7);
    out.push(0x80 + (8 - start) as u8);
    out.extend_from_slice(&bytes[start..]);
}
#[inline]
pub(crate) fn read_ordered(b: &[u8], at: &mut usize) -> Result<u64> {
    let width = usize::from(*b.get(*at).ok_or_else(|| corrupt("truncated integer key"))?)
        .checked_sub(0x80)
        .ok_or_else(|| corrupt("integer key tag"))?;
    if !(1..=8).contains(&width) {
        return Err(corrupt("integer key width"));
    }
    *at += 1;
    let bytes = b
        .get(*at..*at + width)
        .ok_or_else(|| corrupt("truncated integer key"))?;
    if width > 1 && bytes[0] == 0 {
        return Err(corrupt("noncanonical integer key"));
    }
    // A `copy_from_slice` of a RUNTIME width compiles to a `memcpy` call, and
    // the call costs more than the at-most-eight shifts it is standing in for.
    let mut out = 0u64;
    for b in bytes {
        out = (out << 8) | u64::from(*b);
    }
    *at += width;
    Ok(out)
}
/// Room for a tag and two widest integers, so a keyed lookup is one
/// allocation rather than one per component plus a regrow between them.
const TAGGED_PAIR_BYTES: usize = 1 + 9 + 9;
pub(crate) fn prefix(tag: u8, c: CollectionId) -> Vec<u8> {
    let mut k = Vec::with_capacity(TAGGED_PAIR_BYTES);
    k.push(tag);
    ordered_into(&mut k, c.0 as u64);
    k
}
pub(crate) fn row_key(id: EntityId) -> Vec<u8> {
    let mut k = prefix(0x40, id.collection);
    ordered_into(&mut k, id.sequence);
    k
}
/// True when `key` begins with `prefix`. The prefixes a scan matches per row
/// are a tag and one width-tagged integer -- three or four bytes -- and
/// `starts_with` hands those to the platform's `memcmp`, whose call overhead
/// is most of what a four-byte comparison costs. Counted on a 5M-row key-only
/// enumeration it was 4.6% of the whole walk.
#[inline]
pub(crate) fn has_prefix(key: &[u8], prefix: &[u8]) -> bool {
    if key.len() < prefix.len() {
        return false;
    }
    for (a, b) in key.iter().zip(prefix) {
        if a != b {
            return false;
        }
    }
    true
}
/// The entity id of a primary key whose `0x40 || collection` prefix the caller
/// has ALREADY matched byte for byte against a prefix built from
/// `collection`. The collection half is then not a question -- the bytes that
/// answer it are the bytes that were just compared -- so only the sequence is
/// decoded. `row_id` re-read the tag, re-decoded the collection width, and
/// re-checked a range that the prefix match had already settled, once per row.
#[inline]
pub(crate) fn row_id_after_prefix(k: &[u8], prefix_len: usize, collection: CollectionId) -> Result<EntityId> {
    let mut at = prefix_len;
    let sequence = read_ordered(k, &mut at)?;
    if at != k.len() || sequence == 0 {
        return Err(corrupt("entity identity"));
    }
    Ok(EntityId {
        collection,
        sequence,
    })
}
pub(crate) fn row_id(k: &[u8]) -> Result<EntityId> {
    if k.first() != Some(&0x40) {
        return Err(corrupt("entity key tag"));
    }
    let mut at = 1;
    let c = u32::try_from(read_ordered(k, &mut at)?).map_err(corrupt)?;
    let sequence = read_ordered(k, &mut at)?;
    if at != k.len() || c == 0 || sequence == 0 {
        return Err(corrupt("entity identity"));
    }
    Ok(EntityId {
        collection: CollectionId(c),
        sequence,
    })
}
pub(crate) fn mapping_key(c: CollectionId, key: &str) -> Vec<u8> {
    let mut k = prefix(0x20, c);
    k.extend_from_slice(key.as_bytes());
    k
}
pub(crate) fn name_key(name: &str) -> Vec<u8> {
    let mut k = vec![0x10];
    k.extend_from_slice(name.as_bytes());
    k
}
/// The schema every collection belongs to when its catalog record names none
/// -- every collection written before named schemas existed, and every one
/// created without a schema since.
pub const PUBLIC_SCHEMA: &str = "public";
/// The byte that opens a NAMED SCHEMA's entries in the name keyspace and
/// separates the schema from the table inside one. `0xFF` never occurs in
/// UTF-8, so no public name -- which is the bare UTF-8 after the tag -- can
/// begin with it, and no schema or table name can contain it: the three kinds
/// of `0x10` key cannot collide.
///
/// - `0x10 || name` -- a table in `public` (unchanged since the first release);
/// - `0x10 || 0xFF || schema` -- a named schema, value empty;
/// - `0x10 || 0xFF || schema || 0xFF || name` -- a table in that schema,
///   value the four-byte collection id, as for a public name.
///
/// Every named-schema key sorts after every public one, and a schema's own
/// record sorts first among its tables.
pub(crate) const SCHEMA_MARK: u8 = 0xFF;
/// The name-keyspace entry of `name` inside `schema`. `None` is `public`.
pub(crate) fn name_key_in(schema: Option<&str>, name: &str) -> Vec<u8> {
    match schema {
        None => name_key(name),
        Some(schema) => {
            let mut k = schema_key(schema);
            k.push(SCHEMA_MARK);
            k.extend_from_slice(name.as_bytes());
            k
        }
    }
}
/// The record that says a named schema exists.
pub(crate) fn schema_key(schema: &str) -> Vec<u8> {
    let mut k = vec![0x10, SCHEMA_MARK];
    k.extend_from_slice(schema.as_bytes());
    k
}
/// One `0x10` key, read back: a public table, a named schema, or a table in
/// a named schema.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NameEntry<'a> {
    Table { schema: Option<&'a str>, name: &'a str },
    Schema(&'a str),
}
fn name_utf8(b: &[u8]) -> Result<&str> {
    let s = std::str::from_utf8(b).map_err(|_| corrupt("collection-name encoding"))?;
    if s.is_empty() {
        return Err(corrupt("empty collection or schema name"));
    }
    Ok(s)
}
pub(crate) fn parse_name_key(k: &[u8]) -> Result<NameEntry<'_>> {
    let utf8 = name_utf8;
    match k {
        [0x10, SCHEMA_MARK, rest @ ..] => match rest.iter().position(|b| *b == SCHEMA_MARK) {
            None => Ok(NameEntry::Schema(utf8(rest)?)),
            Some(at) => Ok(NameEntry::Table {
                schema: Some(utf8(&rest[..at])?),
                name: utf8(&rest[at + 1..])?,
            }),
        },
        [0x10, rest @ ..] => Ok(NameEntry::Table {
            schema: None,
            name: utf8(rest)?,
        }),
        _ => Err(corrupt("collection-name key tag")),
    }
}
/// The names a user schema may not take. `public` exists already;
/// `pg_catalog`, `information_schema` and every `pg_` name are PostgreSQL's
/// own, which it refuses as "unacceptable schema name" for the same reason:
/// a client resolves them to the system catalog.
fn check_schema_name(schema: &str) -> Result<()> {
    if schema.is_empty() || schema.len() > 63 {
        return Err(invalid("a schema name must contain 1..63 UTF-8 bytes"));
    }
    let lower = schema.to_ascii_lowercase();
    if lower == PUBLIC_SCHEMA
        || lower == "information_schema"
        || lower.starts_with("pg_")
    {
        return Err(invalid(format!(
            "unacceptable schema name `{schema}`: `public`, `information_schema` and the `pg_` prefix are reserved"
        )));
    }
    Ok(())
}
fn replica_key(tag: u8, id: u32, copy: u8) -> Vec<u8> {
    let mut k = vec![tag, copy];
    k.extend(ordered(id as u64));
    k
}
pub(crate) fn layout_key(id: u32, copy: u8) -> Vec<u8> {
    let mut k = vec![0, 240];
    k.extend_from_slice(&(u64::from(id) * 3 + u64::from(copy)).to_be_bytes());
    k
}
pub(crate) fn vector_key(id: EntityId, field: usize) -> Vec<u8> {
    let mut k = row_key(id);
    k[0] = 0x60;
    k.extend(ordered(field as u64));
    k
}
pub(crate) fn packet(magic: &[u8; 8], payload: &[u8]) -> Result<Vec<u8>> {
    if payload.len() > PAD - 14 {
        return Err(invalid("metadata too large"));
    }
    let mut b = magic.to_vec();
    b.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    b.extend_from_slice(payload);
    b.resize(PAD - 4, 0);
    b.extend_from_slice(&crc32c::crc32c(&b).to_le_bytes());
    Ok(b)
}
pub(crate) fn unpack<'a>(b: &'a [u8], magic: &[u8; 8]) -> Result<&'a [u8]> {
    if b.len() != PAD
        || &b[..8] != magic
        || crc32c::crc32c(&b[..PAD - 4]) != u32::from_le_bytes(b[PAD - 4..].try_into().unwrap())
    {
        return Err(corrupt("metadata checksum/magic/size"));
    }
    let n = u16::from_be_bytes(b[8..10].try_into().unwrap()) as usize;
    if n > PAD - 14 || b[10 + n..PAD - 4].iter().any(|b| *b != 0) {
        return Err(corrupt("metadata length/padding"));
    }
    Ok(&b[10..10 + n])
}
/// Byte 8 of a catalog packet is the frozen flags byte. Bit 0 is the
/// timestamps flag every release has written; bit 1 says the record carries
/// the ten-byte DROPPING tail described in `drop_collection.rs`.
///
/// The placement is deliberate. Every binary that predates the drop refuses a
/// flags byte above 1 (`b[8] > 1` was the whole test), so a record marked
/// DROPPING is refused by an older reader rather than read as live, on all
/// three replicas. That is a second line behind `DROP_FEATURE`, which refuses
/// the file at admission before a record is read at all.
pub(crate) const CATALOG_DROPPING: u8 = 2;
/// Bit 2 of the same frozen flags byte: the record carries a DECLARED-TYPE
/// tail after the name. It is placed in the flags byte for exactly the reason
/// the DROPPING bit was -- a binary that predates it tests `b[8] & !(1|2)`
/// and refuses the record rather than reading the tail as part of the name.
///
/// It is the SECOND line, behind [`DECLARED_FEATURE`], exactly as the
/// DROPPING bit sits behind `DROP_FEATURE`: the feature bit refuses the file
/// at admission, and this byte refuses the record if a file ever reaches a
/// reader without it.
pub(crate) const CATALOG_DECLARED: u8 = 4;
/// Bit 3 of the same frozen flags byte: the record carries a COLUMN RULES
/// tail. See `column_rules.rs`; it is that module's `CATALOG_RULES`, named
/// here beside the two bits it follows so the byte reads in one place.
pub(crate) use column_rules::CATALOG_RULES;
/// Bit 4 of the same frozen flags byte: the record carries a SCHEMA tail,
/// the named schema the collection belongs to. Placed in the flags byte for
/// the reason the three bits before it were: a binary that predates it
/// refuses the record rather than reading the tail as part of the name. It
/// is the second line behind [`SCHEMA_FEATURE`].
pub(crate) const CATALOG_SCHEMA: u8 = 16;
/// Bit 5 of the same frozen flags byte: the record carries an EDGE TABLE
/// tail (`docs/core/EDGE_TABLES.md` §1). The second line behind
/// `EDGE_TABLE_FEATURE`, for the reason [`CATALOG_SCHEMA`] is.
pub(crate) const CATALOG_EDGE: u8 = 32;
/// Bit 6: the record carries a KEY tail ([`KeySpec`]). The second line behind
/// [`KEY_SPEC_FEATURE`].
pub(crate) const CATALOG_KEY: u8 = 64;
/// Bit 7 of the frozen flags byte, its last: the record carries a GRAPH
/// MEMBERSHIPS tail. Behind [`crate::index::graph::property_graph::PROPERTY_GRAPH_FEATURE`].
pub(crate) const CATALOG_GRAPHS: u8 = 128;
/// The logical feature bit that says this file's catalog records at least one
/// table's key declaration ([`KeySpec`]). Additive and monotone like every
/// bit before it: a file that never declares a key column or a key default
/// does not carry it, and a binary that predates it refuses a file that does,
/// whole, as `Unsupported` (Law 8).
pub const KEY_SPEC_FEATURE: u64 = 0x100000;
/// The collection header bit that says this database holds a NAMED SCHEMA:
/// a schema record, or a catalog record with the [`CATALOG_SCHEMA`] tail.
///
/// Additive and monotone, like every bit before it: set in the transaction
/// of the first `create_schema`, never cleared, so a file that has ever held
/// a named schema is refused WHOLE, as `Unsupported`, by a binary that
/// predates the bit -- which would otherwise meet a `0x10 || 0xFF` key it
/// cannot read. A file that never names a schema does not carry it and opens
/// everywhere it opened before.
pub const SCHEMA_FEATURE: u64 = 0x20000;
/// The collection header bit that says this database's catalog carries at
/// least one DECLARED-TYPE pair, i.e. at least one record with the
/// [`CATALOG_DECLARED`] tail.
///
/// Additive and monotone: set in the same transaction that first records a
/// pair, never by opening and never by an ordinary write. It exists for the
/// refusal CLASS. Without it a rollback binary passes header admission,
/// reaches `parse_catalog`, fails `b[8] & !(1 | CATALOG_DROPPING)` and
/// reports an intact, valid, newer file as `Corrupt`. Law 8 separates an
/// unknown-format refusal from damage, so the bit makes that refusal
/// `Unsupported` at admission, before a record is read at all.
pub(crate) const DECLARED_FEATURE: u64 = 0x800;
/// The DROPPING tail: phase, mode, and the entries removed so far.
const CATALOG_DROP_TAIL: usize = 1 + 1 + 8;
fn catalog_bytes(c: &Catalog) -> Result<Vec<u8>> {
    let mut b = c.id.0.to_be_bytes().to_vec();
    b.extend_from_slice(&c.layout.to_be_bytes());
    b.push(
        u8::from(c.timestamps)
            | if c.drop.is_some() { CATALOG_DROPPING } else { 0 }
            | if c.declared.is_empty() { 0 } else { CATALOG_DECLARED }
            | if c.rules.is_empty() { 0 } else { CATALOG_RULES }
            | if c.schema.is_none() { 0 } else { CATALOG_SCHEMA }
            | if c.edge.is_none() { 0 } else { CATALOG_EDGE }
            | if c.key.is_none() { 0 } else { CATALOG_KEY }
            | if c.graphs.is_empty() { 0 } else { CATALOG_GRAPHS },
    );
    if let Some(d) = c.drop {
        b.push(d.phase.byte());
        b.push(d.mode.byte());
        b.extend_from_slice(&d.removed.to_be_bytes());
    }
    if c.declared.is_empty()
        && c.rules.is_empty()
        && c.schema.is_none()
        && c.edge.is_none()
        && c.key.is_none()
        && c.graphs.is_empty()
    {
        b.extend_from_slice(c.name.as_bytes());
    } else {
        // With a tail the name can no longer be "the rest of the packet", so
        // it is length-prefixed and the tails follow it, each behind its own
        // flag bit and in bit order.
        b.extend_from_slice(&(c.name.len() as u16).to_be_bytes());
        b.extend_from_slice(c.name.as_bytes());
        if !c.declared.is_empty() {
            let count = u16::try_from(c.declared.len())
                .map_err(|_| invalid("at most 65535 declared column types"))?;
            b.extend_from_slice(&count.to_be_bytes());
            for (field, declared) in &c.declared {
                if field.is_empty()
                    || field.len() > 255
                    || declared.is_empty()
                    || declared.len() > 255
                {
                    return Err(invalid("declared column type entries are 1..255 bytes"));
                }
                b.push(field.len() as u8);
                b.extend_from_slice(field.as_bytes());
                b.push(declared.len() as u8);
                b.extend_from_slice(declared.as_bytes());
            }
        }
        if !c.rules.is_empty() {
            let count = u16::try_from(c.rules.len())
                .map_err(|_| invalid("at most 65535 column rules"))?;
            b.extend_from_slice(&count.to_be_bytes());
            for (field, rule) in &c.rules {
                column_rules::encode_rule(&mut b, field, rule)?;
            }
        }
        if let Some(schema) = &c.schema {
            check_schema_name(schema)?;
            b.push(schema.len() as u8);
            b.extend_from_slice(schema.as_bytes());
        }
        if let Some(edge) = &c.edge {
            edge.encode(&mut b)?;
        }
        if let Some(key) = &c.key {
            column_rules::encode_key_spec(&mut b, key)?;
        }
        if !c.graphs.is_empty() {
            crate::index::graph::property_graph::encode_memberships(&mut b, &c.graphs)?;
        }
    }
    packet(CATALOG_MAGIC, &b)
}
fn parse_catalog(b: &[u8]) -> Result<Catalog> {
    let b = unpack(b, CATALOG_MAGIC)?;
    if b.len() < 10
        || b[8]
            & !(1
                | CATALOG_DROPPING
                | CATALOG_DECLARED
                | CATALOG_RULES
                | CATALOG_SCHEMA
                | CATALOG_EDGE
                | CATALOG_KEY
                | CATALOG_GRAPHS)
            != 0
    {
        return Err(corrupt("catalog fields"));
    }
    let id = u32::from_be_bytes(b[..4].try_into().unwrap());
    let layout = u32::from_be_bytes(b[4..8].try_into().unwrap());
    let mut at = 9;
    let drop = if b[8] & CATALOG_DROPPING != 0 {
        if b.len() < 9 + CATALOG_DROP_TAIL + 1 {
            return Err(corrupt("catalog drop tail"));
        }
        at = 9 + CATALOG_DROP_TAIL;
        Some(DropState {
            phase: DropPhase::from_byte(b[9])?,
            mode: DropMode::from_byte(b[10])?,
            removed: u64::from_be_bytes(b[11..19].try_into().unwrap()),
        })
    } else {
        None
    };
    let mut declared = Vec::new();
    let mut rules = Vec::new();
    let mut schema = None;
    let mut edge = None;
    let mut key = None;
    let mut graphs = Vec::new();
    let name = if b[8]
        & (CATALOG_DECLARED | CATALOG_RULES | CATALOG_SCHEMA | CATALOG_EDGE | CATALOG_KEY | CATALOG_GRAPHS)
        == 0
    {
        std::str::from_utf8(&b[at..]).map_err(corrupt)?.to_owned()
    } else {
        let mut read = |n: usize| -> Result<&[u8]> {
            let out = b.get(at..at + n).ok_or_else(|| corrupt("catalog tail"))?;
            at += n;
            Ok(out)
        };
        let size = u16::from_be_bytes(read(2)?.try_into().unwrap()) as usize;
        let name = std::str::from_utf8(read(size)?).map_err(corrupt)?.to_owned();
        if b[8] & CATALOG_DECLARED != 0 {
            let count = u16::from_be_bytes(read(2)?.try_into().unwrap()) as usize;
            for _ in 0..count {
                let n = read(1)?[0] as usize;
                let field = std::str::from_utf8(read(n)?).map_err(corrupt)?.to_owned();
                let n = read(1)?[0] as usize;
                let spelling = std::str::from_utf8(read(n)?).map_err(corrupt)?.to_owned();
                if field.is_empty() || spelling.is_empty() {
                    return Err(corrupt("catalog declared type entry"));
                }
                declared.push((field, spelling));
            }
        }
        if b[8] & CATALOG_RULES != 0 {
            let count = u16::from_be_bytes(read(2)?.try_into().unwrap()) as usize;
            for _ in 0..count {
                rules.push(column_rules::decode_rule(|n| read(n).map(<[u8]>::to_vec))?);
            }
        }
        if b[8] & CATALOG_SCHEMA != 0 {
            let n = read(1)?[0] as usize;
            let named = std::str::from_utf8(read(n)?).map_err(corrupt)?.to_owned();
            check_schema_name(&named).map_err(|_| corrupt("catalog schema tail"))?;
            schema = Some(named);
        }
        if b[8] & CATALOG_EDGE != 0 {
            edge = Some(crate::index::graph::edge_table::EdgeTableRecord::decode(|n| {
                read(n).map(<[u8]>::to_vec)
            })?);
        }
        if b[8] & CATALOG_KEY != 0 {
            key = Some(column_rules::decode_key_spec(|n| read(n).map(<[u8]>::to_vec))?);
        }
        if b[8] & CATALOG_GRAPHS != 0 {
            graphs = crate::index::graph::property_graph::decode_memberships(|n| {
                read(n).map(<[u8]>::to_vec)
            })?;
        }
        if at != b.len() {
            return Err(corrupt("catalog declared type tail"));
        }
        name
    };
    if id == 0 || layout == 0 || name.is_empty() || name.len() > 255 {
        return Err(corrupt("catalog domain"));
    }
    Ok(Catalog {
        id: CollectionId(id),
        name,
        layout,
        timestamps: b[8] & 1 == 1,
        drop,
        declared,
        rules,
        schema,
        edge,
        key,
        graphs,
    })
}
/// The kernel's own `E4LIMIT1` record: a damaged one is corruption, a valid
/// one this page-WAL release cannot honour (e.g. more readers than slots) is
/// refused as unsupported, not silently narrowed.
fn decode_limits(b: &[u8]) -> Result<ResourceLimits> {
    let l = ResourceLimits::decode(b)
        .map_err(|e| corrupt(format!("persisted resource policy: {e:?}")))?;
    check_limits(l).map_err(|e| Error::Unsupported(format!("persisted resource policy: {e:?}")))
}
/// Every logical index feature bit this binary implements, in one place.
///
/// The table, low bit first: `0x1` typed indexes exist; `0x2` graph; `0x4`
/// exact vector; `0x8` spatial point; `0x10` text; `0x20` quantized vector;
/// `0x40` packed text posting segments; `0x80` per-index B-trees; `0x100`
/// geometry index; `0x200` DROPPING collections; `0x400` expression index;
/// `0x800` declared-type catalog tail; `0x1000` COLUMN RULES catalog tail;
/// `0x2000` live row-count records; `0x4000` graph ENDPOINT SETS; `0x8000`
/// the VAMANA GRAPH keyspaces `0x7D` (node heads) and `0x7F` (adjacency)
/// ([`crate::index::vector::graph`]);
/// `0x10000` JSON-path expression indexes (`IndexExpr::JsonText`, descriptor
/// version 4); `0x20000` named schemas ([`SCHEMA_FEATURE`]); `0x40000`
/// independent EDGE IDENTITY -- id-bearing edge keys and the edge-id
/// allocator under tag `0x09` ([`crate::index::graph::EDGE_ID_FEATURE`]).
/// `0x80000` EDGE TABLES -- the catalog's edge tail
/// ([`crate::index::graph::edge_table::EDGE_TABLE_FEATURE`]).
/// `0x100000` KEY declarations -- the catalog's key tail ([`KEY_SPEC_FEATURE`]).
/// `0x200000` CONSTANT column defaults
/// ([`column_rules::CONSTANT_DEFAULT_FEATURE`]).
/// `0x400000` PROPERTY GRAPH definitions -- the catalog's memberships tail
/// ([`crate::index::graph::property_graph::PROPERTY_GRAPH_FEATURE`]).
/// `0x800000` TRIGRAM text indexes -- a text descriptor whose analyzer is 2
/// ([`crate::index::text::TRIGRAM_FEATURE`]).
/// `0x1000000` entity FOREIGN KEYS -- a column rule with a REFERENCES target
/// ([`column_rules::FK_CONSTRAINT_FEATURE`]).
/// `0x2000000` text RUNS, 0.21.0 ([`crate::index::text::runs::RUN_FEATURE`]).
/// The mask is therefore `0x3ffffff`.
/// Every one is additive: set in the same transaction as the first record
/// that uses it, never cleared, and a file that declares a bit outside this
/// mask is refused as `Unsupported` at admission (Law 8).
///
/// The collection header carries the set of logical index features the file
/// actually uses. This binary opens a file only when that set is a subset of
/// this mask; a file that declares anything outside it is refused whole,
/// before a byte of it is read (Law 8). Bit 0 is the always-set "typed indexes
/// exist" marker; the rest are one bit per index family. It is `pub` because
/// the compatibility fixture binaries report it in their `--version` JSON, and
/// the fixtures must never be able to disagree with the engine about what this
/// build accepts.
pub const SUPPORTED_LOGICAL_FEATURES: u64 = 1
    | crate::index::graph::GRAPH_FEATURE
    | crate::index::vector::exact::VECTOR_FEATURE
    | crate::index::spatial::point::SPATIAL_FEATURE
    | crate::index::text::TEXT_FEATURE
    | crate::index::text::segments::SEGMENT_FEATURE
    | crate::index::text::runs::RUN_FEATURE
    | crate::index::vector::quantized::QUANTIZED_VECTOR_FEATURE
    | catalog::INDEX_TREE_FEATURE
    | catalog::EXPRESSION_FEATURE
    | crate::index::spatial::geometry_index::GEOMETRY_FEATURE
    | drop_collection::DROP_FEATURE
    | DECLARED_FEATURE
    | column_rules::COLUMN_RULES_FEATURE
    | row_count::ROW_COUNT_FEATURE
    | crate::index::graph::endpoints::ENDPOINT_FEATURE
    | crate::index::vector::graph::VAMANA_FEATURE
    | crate::index::graph::edge_table::EDGE_TABLE_FEATURE
    | KEY_SPEC_FEATURE
    | column_rules::CONSTANT_DEFAULT_FEATURE
    | column_rules::FK_CONSTRAINT_FEATURE
    | crate::index::graph::property_graph::PROPERTY_GRAPH_FEATURE
    | catalog::JSON_EXPRESSION_FEATURE
    | SCHEMA_FEATURE
    | crate::index::graph::EDGE_ID_FEATURE
    | crate::index::text::TRIGRAM_FEATURE;
/// One header's feature word against the mask a binary implements.
///
/// Split out of [`parse_header`] so a test can put an OLDER mask in place of
/// this build's own and ask what that binary answers for a file this build
/// writes. The answer must be `Unsupported` -- the bytes are intact and the
/// file is merely newer -- never `Corrupt` (Law 8).
fn admit_features(features: u64, supported: u64) -> Result<()> {
    if features & 1 == 0 || features & !supported != 0 {
        return Err(Error::Unsupported(format!(
            "logical index features {features:#x}"
        )));
    }
    Ok(())
}
fn header_bytes(h: HeaderInfo) -> Result<Vec<u8>> {
    let mut payload = h.next_collection.to_be_bytes().to_vec();
    payload.extend_from_slice(&h.next_layout.to_be_bytes());
    if let Some(i) = h.indexes {
        payload.extend_from_slice(&i.features.to_be_bytes());
        payload.extend_from_slice(&i.next.to_be_bytes());
        payload.extend_from_slice(&i.count.to_be_bytes());
    }
    if let Some(l) = h.limits {
        payload.extend(l.encode());
    }
    packet(
        if h.indexes.is_some() {
            INDEX_HEADER_MAGIC
        } else {
            HEADER_MAGIC
        },
        &payload,
    )
}
fn parse_header(b: &[u8]) -> Result<HeaderInfo> {
    if b.len() == PAD
        && b.starts_with(b"E4COLL")
        && &b[..8] != HEADER_MAGIC
        && &b[..8] != INDEX_HEADER_MAGIC
    {
        // An unknown version is authoritative only inside an intact packet.
        // A damaged magic byte must still allow an independent replica to win.
        unpack(b, b[..8].try_into().unwrap())?;
        return Err(Error::Unsupported(format!(
            "typed-collection header version {:?} is newer than this binary",
            String::from_utf8_lossy(&b[..7])
        )));
    }
    let indexed = b.get(..8) == Some(INDEX_HEADER_MAGIC.as_slice());
    let b = unpack(
        b,
        if indexed {
            INDEX_HEADER_MAGIC
        } else {
            HEADER_MAGIC
        },
    )?;
    let base = if indexed { 28 } else { HEADER_PLAIN };
    if b.len() != base && b.len() != base + (HEADER_LIMITED - HEADER_PLAIN) {
        return Err(Error::Unsupported(format!(
            "typed-collection header payload of {} bytes is not implemented by this binary",
            b.len()
        )));
    }
    let a = u32::from_be_bytes(b[..4].try_into().unwrap());
    let z = u32::from_be_bytes(b[4..8].try_into().unwrap());
    if a == 0 || z == 0 {
        return Err(corrupt("header counters"));
    }
    Ok(HeaderInfo {
        next_collection: a,
        next_layout: z,
        limits: (b.len() != base)
            .then(|| decode_limits(&b[base..]))
            .transpose()?,
        indexes: if indexed {
            let features = u64::from_be_bytes(b[8..16].try_into().unwrap());
            admit_features(features, SUPPORTED_LOGICAL_FEATURES)?;
            let next = u64::from_be_bytes(b[16..24].try_into().unwrap());
            let count = u32::from_be_bytes(b[24..28].try_into().unwrap());
            if next == 0 || u64::from(count) >= next {
                return Err(corrupt("index allocator/count"));
            }
            Some(IndexHeader {
                features,
                next,
                count,
            })
        } else {
            None
        },
    })
}
/// Agreeing intact copies win; a damaged page or descriptor loses one copy,
/// not all metadata. Conflicting valid copies are an error, never a vote. An
/// unsupported-but-intact copy is reported as such rather than as damage.
pub(crate) fn replicas<T: PartialEq>(
    mut get: impl FnMut(&[u8]) -> Result<Option<Vec<u8>>>,
    keys: impl Fn(u8) -> Vec<u8>,
    parse: impl Fn(&[u8]) -> Result<T>,
) -> Result<T> {
    let mut good = None;
    for copy in 0..3 {
        match get(&keys(copy)) {
            Ok(Some(b)) => match parse(&b) {
                Ok(value) => {
                    if good.as_ref().is_some_and(|old| old != &value) {
                        return Err(corrupt("conflicting metadata copies"));
                    }
                    good = Some(value);
                }
                Err(e @ Error::Unsupported(_)) => return Err(e),
                Err(_) => {}
            },
            Ok(None) | Err(Error::Kernel(kernel::Error::Corrupt { .. })) => {}
            Err(e) => return Err(e),
        }
    }
    good.ok_or_else(|| corrupt("all metadata copies missing or damaged"))
}
fn read_header(s: &PageWalStore) -> Result<HeaderInfo> {
    read_header_any(s).map(|(h, _)| h)
}
/// The header of either format: a 0.18 header, or the header facts of a
/// Register file together with its Register.
fn read_header_any(
    s: &PageWalStore,
) -> Result<(HeaderInfo, Option<crate::supportive::header::Supportive>)> {
    if crate::supportive::header::anchored(s)? {
        let sup = crate::supportive::header::Supportive::read(s)?;
        let h = header_of(&sup, catalog::registry_count(s, Some(&sup))?)?;
        return Ok((h, Some(sup)));
    }
    let h = read_header_legacy(s)?;
    if !crate::supportive::header::legacy_mode() {
        return Err(Error::Unsupported(
            "this database is in the 0.18 format; 0.19 opens it after `sekejap-upgrade --apply <path>`, which keeps the original directory as the backup".into(),
        ));
    }
    Ok((h, None))
}
/// A Register file's header facts in the 0.18 shape the engine reads, with
/// the index count the caller derived from the registry.
pub(crate) fn header_of(
    sup: &crate::supportive::header::Supportive,
    count: u32,
) -> Result<HeaderInfo> {
    let f = &sup.fields;
    let indexes = match f.index {
        Some((features, next)) => {
            admit_features(features, SUPPORTED_LOGICAL_FEATURES)?;
            if u64::from(count) >= next {
                return Err(corrupt("index allocator/count"));
            }
            Some(IndexHeader { features, next, count })
        }
        None => None,
    };
    Ok(HeaderInfo {
        next_collection: f.next_collection,
        next_layout: f.next_layout,
        limits: f.limits.as_deref().map(decode_limits).transpose()?,
        indexes,
    })
}
fn read_header_legacy(s: &PageWalStore) -> Result<HeaderInfo> {
    replicas(
        |k| s.get(k).map_err(Error::from),
        |i| vec![0, 0, i],
        parse_header,
    )
}
fn validate_features(
    s: &PageWalStore,
    header: Option<IndexHeader>,
    sup: Option<&crate::supportive::header::Supportive>,
) -> Result<()> {
    catalog::validate_catalog(s, header, sup)?;
    crate::index::graph::validate_graph(
        s,
        header.is_some_and(|h| h.features & crate::index::graph::GRAPH_FEATURE != 0),
        header.is_some_and(|h| {
            h.features & crate::index::graph::endpoints::ENDPOINT_FEATURE != 0
        }),
        header.is_some_and(|h| h.features & crate::index::graph::EDGE_ID_FEATURE != 0),
        sup,
    )
}
/// The typed refusal the page-WAL runs before it normalizes or creates
/// anything. The precise collection error is kept in `detail`; the kernel
/// sees an opaque refusal.
fn typed_check(s: &PageWalStore, detail: &RefCell<Option<Error>>) -> kernel::Result<()> {
    match read_header_any(s).and_then(|(h, sup)| validate_features(s, h.indexes, sup.as_ref())) {
        Ok(()) => Ok(()),
        Err(e) => {
            *detail.borrow_mut() = Some(e);
            Err(kernel::Error::Corrupt {
                page_no: 0,
                why: "typed-collection catalog refused before open",
            })
        }
    }
}

impl Database {
    pub fn create(path: impl AsRef<Path>, config: Config) -> Result<Self> {
        Self::create_inner(path.as_ref(), config, None)
    }
    /// Create with a persisted resource policy. Every field is enforced on
    /// this path or the policy is refused before the directory exists; see
    /// `collection_backend::check_limits`.
    pub fn create_limited(
        path: impl AsRef<Path>,
        config: Config,
        limits: ResourceLimits,
    ) -> Result<Self> {
        Self::create_inner(path.as_ref(), config, Some(limits))
    }
    fn create_inner(path: &Path, config: Config, limits: Option<ResourceLimits>) -> Result<Self> {
        let (cache, sync) = check_config(&config).map_err(Error::Unsupported)?;
        let limits = limits.map(check_limits).transpose()?;
        let store = Backend::create(path, cache, sync, limits)?;
        let mut db = Self::wrap(store, false, limits, None);
        if crate::supportive::header::create_switch() {
            let policy = limits.map(|l| l.encode());
            db.supportive = Some(crate::supportive::header::Supportive::create(
                db.writer()?,
                policy,
            )?);
        } else {
            db.write_header(1, 1)?;
        }
        db.commit()?;
        Ok(db)
    }
    /// Open the single writer. The catalog header is validated before the
    /// page-WAL normalizes anything: an unsupported or damaged catalog, an
    /// unknown storage feature, or a non-page-WAL directory is refused with
    /// the source byte-for-byte untouched.
    pub fn open(path: impl AsRef<Path>, config: Config) -> Result<Self> {
        let path = path.as_ref();
        let (cache, sync) = check_config(&config).map_err(Error::Unsupported)?;
        if path.join("data").exists() && !path.join("writer.lock").exists() {
            return Err(Error::Unsupported(
                "not a V2 page-WAL typed-collection database (no writer.lock)".into(),
            ));
        }
        let detail = RefCell::new(None);
        let store = Backend::open(path, cache, sync, |s| typed_check(s, &detail));
        let store = match store {
            Ok(s) => s,
            Err(k) => return Err(detail.into_inner().unwrap_or_else(|| Error::from(k))),
        };
        let (h, supportive) = read_header_any(store.store())?;
        let mut db = Self::wrap(store, false, h.limits, h.indexes);
        db.supportive = supportive;
        db.dropping = drop_collection::scan_dropping(db.store.store(), h.indexes, db.supportive.as_ref())?;
        if let Some(l) = h.limits {
            db.store.install_limits(l)?;
        }
        Ok(db)
    }
    /// Read-only view of the newest PUBLISHED transaction, beside a writer in
    /// this or another process, or of the committed files when no writer is
    /// alive. The typed catalog check runs inside admission, before any
    /// coordination file is created. Holds a reader slot for its life, which
    /// defers (never blocks) the writer's checkpoint; a persisted `readers`
    /// bound is enforced by the slot index.
    pub fn open_snapshot(path: impl AsRef<Path>, config: Config) -> Result<Self> {
        // A snapshot issues no barrier of its own, so the mode is not
        // carried onto the read-only handle; the config is still checked so
        // an unsupported one is refused at every door.
        let (cache, _sync) = check_config(&config).map_err(Error::Unsupported)?;
        let detail = RefCell::new(None);
        let limits = std::cell::Cell::new(None);
        let index_header = std::cell::Cell::new(None);
        let supportive = RefCell::new(None);
        // The typed check also hands the persisted reader bound to the
        // page-WAL, which enforces it on the slot this handle holds.
        let store = Backend::open_snapshot(path.as_ref(), cache, |s| {
            match read_header_any(s).and_then(|(h, sup)| {
                validate_features(s, h.indexes, sup.as_ref())?;
                *supportive.borrow_mut() = sup;
                Ok(h)
            }) {
                Ok(h) => {
                    index_header.set(h.indexes);
                    limits.set(h.limits);
                    Ok(h.limits.map(|l| l.readers as usize))
                }
                Err(e) => {
                    *detail.borrow_mut() = Some(e);
                    Err(kernel::Error::Corrupt {
                        page_no: 0,
                        why: "typed-collection catalog refused before open",
                    })
                }
            }
        });
        let store = match store {
            Ok(s) => s,
            Err(k) => return Err(detail.into_inner().unwrap_or_else(|| Error::from(k))),
        };
        let mut db = Self::wrap(store, true, limits.get(), index_header.get());
        db.supportive = supportive.into_inner();
        db.dropping = drop_collection::scan_dropping(db.store.store(), db.index_header, db.supportive.as_ref())?;
        Ok(db)
    }
    fn wrap(
        store: Backend,
        read_only: bool,
        limits: Option<ResourceLimits>,
        index_header: Option<IndexHeader>,
    ) -> Self {
        Self {
            path: store.dir().to_owned(),
            store,
            read_only,
            failed: false,
            sequence: None,
            catalog_cache: RefCell::new(None),
            bound_edge_types: RefCell::new(None),
            bag_maps: RefCell::new(None),
            edge_drop_cursor: None,
            row_id_blocks: BTreeMap::new(),
            row_id_pending: BTreeMap::new(),
            edge_id_block: None,
            layout_cache: RefCell::new(None),
            clock: Arc::new(SystemClock),
            limits,
            index_header,
            supportive: None,
            graph_header_cache: Cell::new(None),
            index_cache: RefCell::new(Vec::new()),
            text_runs_cache: RefCell::new(Vec::new()),
            text_form: None,
            index_list_cache: RefCell::new(None),
            index_list_generation: Cell::new(0),
            allocated: BTreeMap::new(),
            create_index_trees: catalog::create_index_trees(),
            user_writes_pending: false,
            bulk_depth: 0,
            row_counts: Default::default(),
            row_count_backfill: None,
            dropping: None,
            endpoint_state: Cell::new(None),
            endpoint_backfill_at: None,
            endpoint_backfill_seen: 0,
            endpoint_backfill_written: 0,
            edge_id_next: None,
            edge_id_dirty: false,
            endpoint_written: BTreeSet::new(),
            fold_release: None,
        }
    }
    pub fn set_clock(&mut self, clock: Arc<dyn Clock>) {
        self.clock = clock;
    }
    /// Whether scalar and spatial indexes created through this handle get
    /// their own B-tree.
    pub fn create_index_trees(&self) -> bool {
        self.create_index_trees
    }
    /// Choose whether scalar and spatial indexes created from now on through
    /// this handle own a tree. Existing indexes are unaffected.
    pub fn set_create_index_trees(&mut self, on: bool) {
        self.create_index_trees = on;
    }
    /// The persisted resource policy, if the database was created with one.
    pub fn limits(&self) -> Option<ResourceLimits> {
        self.limits
    }
    /// Current (data extent, WAL) bytes of the underlying page-WAL store.
    /// The 96-byte publication hint (`readers.lock`) is not included.
    pub fn storage_bytes(&self) -> Result<(u64, u64)> {
        let s = self.store()?;
        Ok((s.data_bytes(), s.wal_bytes()))
    }
    /// The committed WAL has reached the size at which the automatic
    /// checkpoint folds it. A holder of long-lived snapshots (the service)
    /// asks this to know when to give their slots back for a fold.
    pub fn checkpoint_due(&self) -> Result<bool> {
        Ok(self.store()?.checkpoint_due())
    }
    /// Tell this handle how its owner gives back a reader slot it holds on
    /// the same database.
    ///
    /// The service keeps a published read view open at every instant, and a
    /// checkpoint cannot fold the log while any reader holds a slot. Its own
    /// fold point runs at the end of a writer's commit. A long bounded
    /// operation -- a `DROP TABLE` -- commits many steps inside ONE statement
    /// and never reaches that point, so without this its log grew until the
    /// page-WAL allowance refused it. With a release installed, the operation
    /// calls it between steps when a fold is due, then checkpoints.
    pub fn set_fold_release(&mut self, release: Option<FoldRelease>) {
        self.fold_release = release;
    }
    /// Commit one step of a long bounded operation, then fold the log if it
    /// is due, first asking the owner to give back its reader slot (see
    /// [`Database::set_fold_release`]).
    ///
    /// A deferred fold (`Ok(false)`: a slot is still held elsewhere) is not
    /// an error: the committed step holds, and the next step tries again.
    pub(crate) fn commit_step(&mut self) -> Result<()> {
        self.commit()?;
        if !self.checkpoint_due()? {
            return Ok(());
        }
        if let Some(release) = self.fold_release.clone() {
            release();
        }
        self.checkpoint()?;
        Ok(())
    }
    /// Distinct pages held by the WAL index since the last checkpoint: what a
    /// persisted `tracked_pages` policy bounds. `None` for snapshots.
    pub fn tracked_pages(&self) -> Result<Option<usize>> {
        Ok(self.store()?.tracked_pages())
    }
    /// Diagnostic only. Stream every persisted key/value under `prefix` in key
    /// order and return how many entries were seen. Derived-index equivalence
    /// tests need the exact persisted bytes; Law 1 refuses to hand them a `Vec`
    /// of a whole index, so the caller folds each entry as it arrives.
    #[doc(hidden)]
    pub fn raw_for_each(&self, prefix: &[u8], f: &mut dyn FnMut(&[u8], &[u8])) -> Result<u64> {
        let mut seen = 0;
        for row in self.store()?.range(prefix)? {
            let (k, v) = row?;
            if !k.starts_with(prefix) {
                break;
            }
            f(&k, &v);
            seen += 1;
        }
        Ok(seen)
    }
    /// Diagnostic only: every entry of ONE index under `prefix`, wherever that
    /// index keeps them.
    ///
    /// `raw_for_each` walks the primary tree, which is where a version-1 index
    /// lives. A version-2 index's entries are the same keys and the same
    /// values in its own tree, so this resolves the descriptor and scans
    /// there. It exists so a test can compare the two layouts' ENTRY SETS
    /// directly: same digest, different tree.
    #[doc(hidden)]
    pub fn index_for_each(
        &self,
        id: catalog::IndexId,
        prefix: &[u8],
        f: &mut dyn FnMut(&[u8], &[u8]),
    ) -> Result<u64> {
        let i = match self.index_info(id) {
            Ok(i) => i,
            Err(Error::NotFound(_)) => return self.raw_for_each(prefix, f),
            Err(e) => return Err(e),
        };
        let mut seen = 0;
        for row in self.index_range(&i, prefix)?.into_iter().flatten() {
            let (k, v) = row?;
            if !k.starts_with(prefix) {
                break;
            }
            f(&k, &v);
            seen += 1;
        }
        Ok(seen)
    }
    /// Diagnostic only: the tree id and root page of an index that owns a
    /// tree, or `None` when its entries live in the primary tree.
    #[doc(hidden)]
    pub fn index_tree(&self, id: catalog::IndexId) -> Result<Option<(u16, u32)>> {
        Ok(self.index_info(id)?.tree.map(|t| (t.id, t.root)))
    }
    /// Diagnostic only: `(tree_id, root)` for every index in this database
    /// that owns a tree. Empty on a database whose indexes all live in the
    /// primary tree, which is every database written before this format.
    #[doc(hidden)]
    pub fn index_trees(&self) -> Result<Vec<(u16, u32)>> {
        let mut out = Vec::new();
        let store = self.store()?;
        let mut ids = Vec::new();
        for row in store.range(&[catalog::REGISTRY])? {
            let (k, _) = row?;
            if k.first() != Some(&catalog::REGISTRY) {
                break;
            }
            let mut at = 1;
            ids.push(catalog::IndexId(read_ordered(&k, &mut at)?));
        }
        for id in ids {
            if let Some(t) = self.index_info(id)?.tree {
                out.push((t.id, t.root));
            }
        }
        Ok(out)
    }
    /// Diagnostic only: buffer-pool page accesses (hits + misses) since this
    /// handle opened. This is the unit the repo measures write cost in; it is
    /// exact and does not move with the machine.
    #[doc(hidden)]
    pub fn pool_accesses(&self) -> Result<u64> {
        Ok(self.store()?.store().pool_accesses())
    }
    /// Diagnostic only: buffer-pool (hits, misses, evictions, clock sweep
    /// steps). `pool_accesses` is their first two summed; a scan budget needs
    /// them apart, because a MISS is a pread and a checksum and a hit is a
    /// hash lookup.
    #[doc(hidden)]
    pub fn pool_counters(&self) -> Result<(u64, u64, u64, u64)> {
        Ok(self.store()?.store().pool_counters())
    }
    /// Diagnostic only: count the primary rows of one collection through the
    /// kernel's callback walk -- one pin and one validation per leaf, no
    /// allocation and no engine work at all. The floor a key-only page is
    /// measured against.
    #[doc(hidden)]
    pub fn diag_scan_for_each_ref(&self, c: CollectionId) -> Result<u64> {
        let prefix = prefix(0x40, c);
        let mut seen = 0u64;
        self.store()?.range(&prefix)?.for_each_ref(|key, _| {
            if !key.starts_with(&prefix) {
                return false;
            }
            seen += 1;
            true
        })?;
        Ok(seen)
    }
    /// Diagnostic only: the same rows through the PULL cursor the entity
    /// driver uses -- peek, decode the id, step -- with nothing else on top.
    /// The difference from `diag_scan_for_each_ref` is what the pull shape
    /// itself costs; the difference from a key-only page is the engine.
    #[doc(hidden)]
    pub fn diag_scan_pull(&self, c: CollectionId, decode_id: bool) -> Result<u64> {
        let prefix = prefix(0x40, c);
        let mut iter = self.store()?.range(&prefix)?;
        let mut seen = 0u64;
        loop {
            let ok = {
                let Some((key, _)) = iter.peek_ref()? else { break };
                if !key.starts_with(&prefix) {
                    break;
                }
                if decode_id {
                    row_id(key)?;
                }
                true
            };
            if !ok {
                break;
            }
            iter.step();
            seen += 1;
        }
        Ok(seen)
    }
    /// Diagnostic only: (hits, attempts) of the per-keyspace append hints.
    #[doc(hidden)]
    pub fn tag_hint_stats(&self) -> Result<(u64, u64, u64)> {
        Ok(self.store()?.store().tag_hint_stats())
    }
    /// Diagnostic only: monotonic page-WAL I/O counters (frames, fsyncs, bytes).
    #[doc(hidden)]
    pub fn io_counters(&self) -> Result<crate::pagewal::IoCounters> {
        Ok(self.store()?.store().io_counters())
    }
    pub(crate) fn store(&self) -> Result<&Backend> {
        if self.failed {
            return Err(Error::Failed);
        }
        Ok(&self.store)
    }
    pub(crate) fn writer(&mut self) -> Result<&mut Backend> {
        self.ready_write()?;
        // Every mutation this handle makes passes here, and a descriptor
        // rewrite is one of them. See `index_cache`.
        self.index_cache.borrow_mut().clear();
        self.text_runs_cache.borrow_mut().clear();
        Ok(&mut self.store)
    }
    /// Announce that a descriptor or the index registry has just been
    /// written, so no list taken before this call may be believed again.
    /// See `index_list_cache`.
    pub(crate) fn index_descriptors_changed(&self) {
        self.index_list_generation
            .set(self.index_list_generation.get().wrapping_add(1));
        *self.index_list_cache.borrow_mut() = None;
    }
    /// The generation a list must still match to be usable.
    pub(crate) fn index_list_generation(&self) -> u64 {
        self.index_list_generation.get()
    }
    /// Take this collection's descriptor list OUT of the cache, or read it.
    ///
    /// Taking rather than cloning is what makes the cache worth having: the
    /// caller mutates the descriptors it walks (a tree root moves), and a
    /// clone per row would trade four point-gets for a `Vec` of `String`s.
    pub(crate) fn take_index_list(
        &self,
        c: CollectionId,
        generation: u64,
    ) -> Result<Vec<catalog::IndexInfo>> {
        let cached = {
            let mut slot = self.index_list_cache.borrow_mut();
            match slot.take() {
                Some((cached_c, cached_gen, list))
                    if cached_c == c && cached_gen == generation =>
                {
                    Some(list)
                }
                _ => None,
            }
        };
        match cached {
            Some(list) => Ok(list),
            None => self.list_indexes(c),
        }
    }
    /// Give the list back, unless a descriptor changed while it was out.
    pub(crate) fn put_index_list(
        &self,
        c: CollectionId,
        generation: u64,
        list: Vec<catalog::IndexInfo>,
    ) {
        if self.index_list_generation.get() != generation {
            return;
        }
        *self.index_list_cache.borrow_mut() = Some((c, generation, list));
    }
    /// [`Database::index_info`] through the per-handle descriptor cache.
    pub(crate) fn index_info_cached(&self, id: catalog::IndexId) -> Result<catalog::IndexInfo> {
        if let Some((_, info)) = self
            .index_cache
            .borrow()
            .iter()
            .find(|(cached, _)| *cached == id)
        {
            return Ok(info.clone());
        }
        let info = self.index_info(id)?;
        let mut cache = self.index_cache.borrow_mut();
        // One collection may hold `MAX_INDEXES`; beyond that a handle is
        // touching more indexes than one database is allowed to have, so the
        // cache starts again rather than growing without a bound.
        if cache.len() >= catalog::MAX_INDEXES {
            cache.clear();
        }
        cache.push((id, info.clone()));
        Ok(info)
    }
    /// A public write entry point: the caller is changing the database, not
    /// the engine. Everything `ready_write` refuses is still refused; what this
    /// adds is the record that the transaction now holds work only the caller
    /// can decide the fate of, which is what stops a late build from
    /// committing or rolling back someone else's rows. The engine's own index
    /// create/build/drop steps call `ready_write` and deliberately not this.
    /// Does this handle hold work a `commit` would make durable or a
    /// `rollback` would discard? A caller that owns a transaction's end --
    /// a writer guard being dropped -- asks this rather than trusting its own
    /// bookkeeping of what it wrote.
    pub fn has_uncommitted_work(&self) -> bool {
        self.store.is_dirty() || self.sequence.is_some() || self.user_writes_pending
    }
    pub(crate) fn user_write(&mut self) -> Result<()> {
        self.ready_write()?;
        self.user_writes_pending = true;
        Ok(())
    }
    /// Has this uncommitted transaction written enough that a bounded,
    /// resumable loop should commit and continue before the page-WAL
    /// allowance refuses the next append? A drop step deletes until this is
    /// true, then returns not-done so its caller commits and calls again --
    /// which is what keeps dropping one large index (its postings are far
    /// bigger than any entry count suggests) inside the 16 MiB WAL cap.
    ///
    /// The threshold is half the allowance, leaving room for the step's own
    /// state-save commit and the tree rebalancing a run of deletes triggers.
    pub(crate) fn wal_step_spent(&self) -> bool {
        match self.store() {
            Ok(s) => s.wal_bytes().saturating_mul(2) >= s.wal_allowance(),
            Err(_) => false,
        }
    }
    pub(crate) fn ready_write(&self) -> Result<()> {
        self.store()?;
        if self.read_only {
            Err(Error::ReadOnly)
        } else {
            Ok(())
        }
    }
    pub(crate) fn finish<T>(&mut self, result: Result<T>) -> Result<T> {
        if result.is_err() {
            self.failed = true;
        }
        result
    }
    pub(crate) fn replicas<T: PartialEq>(
        &self,
        keys: impl Fn(u8) -> Vec<u8>,
        parse: impl Fn(&[u8]) -> Result<T>,
    ) -> Result<T> {
        let store = self.store()?;
        replicas(|k| store.get(k).map_err(Error::from), keys, parse)
    }
    pub(crate) fn header(&self) -> Result<(u32, u32)> {
        if let Some(s) = &self.supportive {
            self.store()?;
            return Ok((s.fields.next_collection, s.fields.next_layout));
        }
        let h = self.replicas(|i| vec![0, 0, i], parse_header)?;
        Ok((h.next_collection, h.next_layout))
    }
    pub(crate) fn write_header(&mut self, collection: u32, layout: u32) -> Result<()> {
        if let Some(mut s) = self.supportive.take() {
            let index = self.index_header.map(|h| (h.features, h.next));
            let written = self
                .writer()
                .and_then(|w| s.write(w, collection, layout, index));
            self.supportive = Some(s);
            return written;
        }
        let b = header_bytes(HeaderInfo {
            next_collection: collection,
            next_layout: layout,
            limits: self.limits,
            indexes: self.index_header,
        })?;
        for i in 0..3 {
            self.writer()?.put(&[0, 0, i], &b)?;
        }
        Ok(())
    }
    /// The catalog record of a LIVE collection.
    ///
    /// This is the one funnel every reader and every writer passes through --
    /// `collection`, `collection_info`, `alter_collection`, `put`, `update`,
    /// `load_entity`, `get_by_id`, `scan`, `list_indexes` and
    /// `prepare_query` all call it before they touch a row -- so a DROPPING
    /// collection is refused here once, for all of them, exactly the way
    /// `IndexState::Building` is refused for an index by `query_scalar`.
    pub(crate) fn catalog(&self, id: CollectionId) -> Result<Catalog> {
        let c = self.catalog_any(id)?;
        if let Some(d) = c.drop {
            return Err(invalid(format!(
                "collection `{}` is DROPPING (phase {}, {} entries removed): it holds no readable state and accepts no writes; finish it with drop_collection_step",
                c.name,
                d.phase.name(),
                d.removed
            )));
        }
        Ok(c)
    }
    /// The catalog record whatever its state. The drop path itself, and only
    /// the drop path, reads its own collection through this.
    pub(crate) fn catalog_any(&self, id: CollectionId) -> Result<Catalog> {
        self.store()?;
        if let Some(c) = self.catalog_cache.borrow().as_ref().filter(|c| c.id == id) {
            return Ok(c.clone());
        }
        let c = match &self.supportive {
            Some(sup) => register_catalog::read_catalog(self.store()?, sup, id)?
                .ok_or_else(|| corrupt(format!("table {} has no TABL entry", id.0)))?,
            None => self.replicas(
                |i| replica_key(1, id.0, i),
                |b| {
                    let c = parse_catalog(b)?;
                    if c.id != id {
                        return Err(corrupt("catalog identity"));
                    }
                    Ok(c)
                },
            )?,
        };
        // The DROPPING tail and `DROP_FEATURE` are written in one commit and
        // the packet CRC covers the tail, so the two can disagree only through
        // damage. Checking it on a record already in hand costs nothing and
        // closes the direction the header check cannot see: a tail in a file
        // whose header does not declare it.
        if c.drop.is_some()
            && !self
                .index_header
                .is_some_and(|h| h.features & drop_collection::DROP_FEATURE != 0)
        {
            return Err(corrupt("DROPPING catalog record without feature admission"));
        }
        if c.schema.is_some()
            && !self
                .index_header
                .is_some_and(|h| h.features & SCHEMA_FEATURE != 0)
        {
            return Err(corrupt("schema-qualified catalog record without feature admission"));
        }
        *self.catalog_cache.borrow_mut() = Some(c.clone());
        Ok(c)
    }
    pub(crate) fn layout(&self, id: u32) -> Result<Arc<Layout>> {
        self.store()?;
        if let Some(l) = self
            .layout_cache
            .borrow()
            .as_ref()
            .filter(|l| l.id == u64::from(id))
        {
            return Ok(l.clone());
        }
        let l = match &self.supportive {
            Some(sup) => {
                let (_, l) = register_catalog::read_layout(self.store()?, sup, id, None)?
                    .ok_or_else(|| corrupt(format!("layout {id} has no LAYT entry")))?;
                if l.fields.first() != Some(&(KEY_FIELD.to_owned(), Kind::Text)) {
                    return Err(corrupt("layout identity/key slot"));
                }
                l
            }
            None => self.replicas(
                |i| layout_key(id, i),
                |b| {
                    let l = Layout::from_descriptor(b).map_err(corrupt)?;
                    if l.id != u64::from(id)
                        || l.fields.first() != Some(&(KEY_FIELD.to_owned(), Kind::Text))
                    {
                        return Err(corrupt("layout identity/key slot"));
                    }
                    Ok(l)
                },
            )?,
        };
        let l = Arc::new(l);
        *self.layout_cache.borrow_mut() = Some(l.clone());
        Ok(l)
    }
    /// Write a changed catalog record, for a module outside this one that
    /// owns a tail of it (`index/graph/edge_table.rs`).
    pub(crate) fn save_catalog(&mut self, c: &Catalog) -> Result<()> {
        self.persist_catalog(c)
    }
    fn persist_catalog(&mut self, c: &Catalog) -> Result<()> {
        *self.bag_maps.borrow_mut() = None;
        if let Some(mut sup) = self.supportive.take() {
            let written = (|| {
                let w = self.writer()?;
                let old = register_catalog::read_catalog(w, &sup, c.id)?;
                register_catalog::write_catalog(w, &mut sup, old.as_ref(), c)
            })();
            self.supportive = Some(sup);
            written?;
            *self.catalog_cache.borrow_mut() = Some(c.clone());
            return Ok(());
        }
        let b = catalog_bytes(c)?;
        for i in 0..3 {
            self.writer()?.put(&replica_key(1, c.id.0, i), &b)?;
        }
        *self.catalog_cache.borrow_mut() = Some(c.clone());
        Ok(())
    }
    fn persist_layout(&mut self, l: &Layout, table: CollectionId) -> Result<()> {
        *self.bag_maps.borrow_mut() = None;
        if let Some(mut sup) = self.supportive.take() {
            let written = (|| {
                l.validate().map_err(invalid)?;
                register_catalog::write_layout(self.writer()?, &mut sup, table, l)
            })();
            self.supportive = Some(sup);
            written?;
            *self.layout_cache.borrow_mut() = Some(Arc::new(l.clone()));
            return Ok(());
        }
        let b = l.descriptor().map_err(invalid)?;
        for i in 0..3 {
            self.writer()?.put(&layout_key(l.id as u32, i), &b)?;
        }
        *self.layout_cache.borrow_mut() = Some(Arc::new(l.clone()));
        Ok(())
    }
    fn make_layout(id: u32, fields: Vec<(String, Kind)>, timestamps: bool) -> Result<Layout> {
        for (name, _) in &fields {
            if reserved(name) || (timestamps && matches!(name.as_str(), CREATED | UPDATED)) {
                return Err(invalid("managed/reserved field declaration"));
            }
        }
        let mut out = vec![(KEY_FIELD.into(), Kind::Text)];
        out.extend(fields);
        if timestamps {
            out.push((CREATED.into(), Kind::Int));
            out.push((UPDATED.into(), Kind::Int));
        }
        let layout = Layout {
            id: u64::from(id),
            fields: out, absent: Default::default(),
        };
        // The 0.18 descriptor's own 256-column limit is checked where a 0.18
        // file writes one (`persist_layout`).
        layout.validate().map_err(invalid)?;
        Ok(layout)
    }
    pub fn create_collection(
        &mut self,
        name: &str,
        fields: Vec<(String, Kind)>,
        options: CollectionOptions,
    ) -> Result<CollectionId> {
        self.create_collection_declared(name, fields, Vec::new(), options)
    }
    /// The same creation, recording the DECLARED SQL spelling of the columns
    /// whose `Kind` does not carry it (`TIMESTAMPTZ` and `DATE`, both
    /// `Kind::Int`). See [`CollectionInfo::declared`]. Additive: the pairs go
    /// in the catalog record's own tail, behind flag bit 2, and change no row
    /// byte and no index key.
    pub fn create_collection_declared(
        &mut self,
        name: &str,
        fields: Vec<(String, Kind)>,
        declared: Vec<(String, String)>,
        options: CollectionOptions,
    ) -> Result<CollectionId> {
        self.create_collection_rules(name, fields, declared, Vec::new(), options)
    }
    /// The same creation, recording the per-field COLUMN RULES too: a
    /// `DEFAULT` generator, a `NOT NULL` flag, or both. See
    /// [`CollectionInfo::rules`]. Additive: the rules go in the catalog
    /// record's own tail behind flag bit 3, change no row byte and no index
    /// key, and set [`COLUMN_RULES_FEATURE`] in the same transaction.
    pub fn create_collection_rules(
        &mut self,
        name: &str,
        fields: Vec<(String, Kind)>,
        declared: Vec<(String, String)>,
        rules: Vec<(String, ColumnRule)>,
        options: CollectionOptions,
    ) -> Result<CollectionId> {
        self.create_collection_in(PUBLIC_SCHEMA, name, fields, declared, rules, options)
    }
    /// The same creation, inside `schema`. `public` is every collection's
    /// schema unless it names another; a named schema must exist
    /// ([`Database::create_schema`]). The schema goes in the catalog record's
    /// own tail and in the name key; no row byte, no index key and no
    /// collection id depends on it.
    pub fn create_collection_in(
        &mut self,
        schema: &str,
        name: &str,
        fields: Vec<(String, Kind)>,
        declared: Vec<(String, String)>,
        rules: Vec<(String, ColumnRule)>,
        options: CollectionOptions,
    ) -> Result<CollectionId> {
        self.user_write()?;
        let schema = if schema == PUBLIC_SCHEMA {
            None
        } else {
            if !self.schema_exists(schema)? {
                return Err(invalid(format!("schema `{schema}` does not exist")));
            }
            Some(schema.to_owned())
        };
        for (field, _) in &declared {
            if !fields.iter().any(|(n, _)| n == field) {
                return Err(invalid("a declared type names a field of the collection"));
            }
        }
        column_rules::check_rules(&fields, &rules)?;
        if name.is_empty() || name.len() > 255 {
            return Err(invalid("collection name must contain 1..255 UTF-8 bytes"));
        }
        if self
            .collection_in(schema.as_deref().unwrap_or(PUBLIC_SCHEMA), name)?
            .is_some()
        {
            return Err(Error::AlreadyExists);
        }
        let (cid, lid) = self.header()?;
        let next_c = cid
            .checked_add(1)
            .ok_or_else(|| invalid("collection IDs exhausted"))?;
        let next_l = lid
            .checked_add(1)
            .ok_or_else(|| invalid("layout IDs exhausted"))?;
        let layout = Self::make_layout(lid, fields, options.timestamps)?;
        let c = Catalog {
            id: CollectionId(cid),
            name: name.into(),
            layout: lid,
            timestamps: options.timestamps,
            drop: None,
            declared,
            rules,
            schema,
            edge: None,
            key: None,
            graphs: Vec::new(),
        };
        let result = (|| {
            // The feature bit rides the same transaction as the first record
            // that carries the tail, so a file whose catalog has one declares
            // it and an older binary refuses the file at admission.
            if !c.declared.is_empty() {
                self.enable_logical_feature(DECLARED_FEATURE)?;
            }
            if !c.rules.is_empty() {
                self.enable_logical_feature(column_rules::COLUMN_RULES_FEATURE)?;
            }
            if column_rules::has_constant(&c.rules) {
                self.enable_logical_feature(column_rules::CONSTANT_DEFAULT_FEATURE)?;
            }
            if column_rules::has_references(&c.rules) {
                self.enable_logical_feature(column_rules::FK_CONSTRAINT_FEATURE)?;
            }
            self.persist_layout(&layout, c.id)?;
            self.persist_catalog(&c)?;
            self.write_sequence(c.id, 1)?;
            self.put_table_name(c.schema.as_deref(), name, c.id)?;
            // A collection that has just been created holds no rows, so its
            // live count is 0 and needs no walk to establish. The record and
            // `ROW_COUNT_FEATURE` ride this same transaction, which is what
            // makes the bit and the first record one durable fact.
            self.seed_row_count(c.id, 0)?;
            self.write_header(next_c, next_l)?;
            Ok(c.id)
        })();
        self.finish(result)
    }
    /// `ALTER TABLE t RENAME TO new_name`: a NAME record only.
    ///
    /// The `CollectionId` does not change, so every edge, index, layout,
    /// sequence and external-key mapping is untouched; what moves is the one
    /// name -> id entry and the name inside the catalog descriptor, in a
    /// single commit. O(1), and no row is read.
    pub fn rename_collection(&mut self, id: CollectionId, name: &str) -> Result<()> {
        self.user_write()?;
        if name.is_empty() || name.len() > 255 {
            return Err(invalid("collection name must contain 1..255 UTF-8 bytes"));
        }
        let mut c = self.catalog(id)?;
        if c.name == name {
            return Ok(());
        }
        // A rename stays inside the collection's schema, as `ALTER TABLE
        // s.t RENAME TO u` does in PostgreSQL.
        let schema = c.schema.clone();
        if self
            .collection_in(schema.as_deref().unwrap_or(PUBLIC_SCHEMA), name)?
            .is_some()
        {
            return Err(Error::AlreadyExists);
        }
        let old = std::mem::replace(&mut c.name, name.to_owned());
        let result = (|| {
            self.persist_catalog(&c)?;
            self.put_table_name(schema.as_deref(), name, id)?;
            self.delete_table_name(schema.as_deref(), &old)?;
            Ok(())
        })();
        self.finish(result)
    }
    /// A supportive value: on a Register file the entry `key` (version 1),
    /// on a 0.18 file the primary-tree key `legacy`.
    pub(crate) fn entry_get(
        &self,
        key: &crate::supportive::carrier::Key,
        legacy: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let store = self.store()?;
        match &self.supportive {
            Some(sup) => match sup.register.get(store, key)? {
                Some((1, p)) => Ok(Some(p)),
                Some(_) => Err(corrupt("Register entry version")),
                None => Ok(None),
            },
            None => Ok(store.get(legacy)?),
        }
    }
    pub(crate) fn entry_put(
        &mut self,
        key: &crate::supportive::carrier::Key,
        line: crate::supportive::carrier::CensusLine,
        legacy: &[u8],
        value: &[u8],
    ) -> Result<()> {
        if let Some(mut sup) = self.supportive.take() {
            let r = self.writer().and_then(|w| sup.put(w, key, line, value));
            self.supportive = Some(sup);
            return r;
        }
        self.writer()?.put(legacy, value)?;
        Ok(())
    }
    pub(crate) fn entry_delete(
        &mut self,
        key: &crate::supportive::carrier::Key,
        legacy: &[u8],
    ) -> Result<()> {
        if let Some(mut sup) = self.supportive.take() {
            let r = self.writer().and_then(|w| sup.delete(w, key).map(|_| ()));
            self.supportive = Some(sup);
            return r;
        }
        self.writer()?.delete(legacy)?;
        Ok(())
    }
    /// A table's row sequence, from either format.
    fn read_sequence(&self, c: CollectionId) -> Result<u64> {
        if self.supportive.is_some() {
            let key = crate::supportive::schema::sequence_key(u64::from(c.0));
            return match self.entry_get(&key, &[])? {
                Some(p) if p.len() == 8 && p != [0; 8] => Ok(u64::from_be_bytes(p.try_into().unwrap())),
                _ => Err(corrupt("row sequence NEXT")),
            };
        }
        self.replicas(
            |i| replica_key(2, c.0, i),
            |b| {
                let b = unpack(b, COUNTER_MAGIC)?;
                if b.len() != 8 {
                    return Err(corrupt("sequence length"));
                }
                let n = u64::from_be_bytes(b.try_into().unwrap());
                if n == 0 {
                    return Err(corrupt("zero sequence"));
                }
                Ok(n)
            },
        )
    }
    /// The name -> id entry of a table, in either format.
    pub(crate) fn put_table_name(&mut self, schema: Option<&str>, name: &str, id: CollectionId) -> Result<()> {
        if let Some(mut sup) = self.supportive.take() {
            let r = (|| {
                let w = self.writer()?;
                let sid = register_catalog::schema_id(w, &sup, schema)?
                    .ok_or_else(|| invalid("schema does not exist"))?;
                register_catalog::put_table_name(w, &mut sup, sid, name, id)
            })();
            self.supportive = Some(sup);
            return r;
        }
        self.writer()?.put(&name_key_in(schema, name), &id.0.to_be_bytes())?;
        Ok(())
    }
    pub(crate) fn delete_table_name(&mut self, schema: Option<&str>, name: &str) -> Result<()> {
        if let Some(mut sup) = self.supportive.take() {
            let r = (|| {
                let w = self.writer()?;
                let sid = register_catalog::schema_id(w, &sup, schema)?
                    .ok_or_else(|| corrupt("schema nIDX"))?;
                register_catalog::delete_table_name(w, &mut sup, sid, name)
            })();
            self.supportive = Some(sup);
            return r;
        }
        self.writer()?.delete(&name_key_in(schema, name))?;
        Ok(())
    }
    /// The collection called `name` in `public`.
    pub fn collection(&self, name: &str) -> Result<Option<CollectionId>> {
        self.collection_in(PUBLIC_SCHEMA, name)
    }
    /// The collection called `name` in `schema`. One point read.
    pub fn collection_in(&self, schema: &str, name: &str) -> Result<Option<CollectionId>> {
        self.collection_in_mode(schema, name, false)
    }
    /// The collection called `name` in `schema`, resolved even when it is
    /// DROPPING. `collection`/`collection_in` refuse a DROPPING collection
    /// through the live-only `catalog` funnel, which is right for every read
    /// and write; `DROP TABLE` alone needs to see one, so it can RESUME a
    /// drop a previous, interrupted `DROP TABLE` left behind rather than
    /// report the table gone.
    pub fn collection_in_any(&self, schema: &str, name: &str) -> Result<Option<CollectionId>> {
        self.collection_in_mode(schema, name, true)
    }
    fn collection_in_mode(&self, schema: &str, name: &str, include_dropping: bool) -> Result<Option<CollectionId>> {
        let named = (schema != PUBLIC_SCHEMA).then_some(schema);
        if named.is_some_and(|s| s.as_bytes().contains(&SCHEMA_MARK))
            || name.as_bytes().contains(&SCHEMA_MARK)
        {
            return Ok(None);
        }
        let id = if let Some(sup) = &self.supportive {
            let store = self.store()?;
            let Some(schema) = register_catalog::schema_id(store, sup, named)? else {
                return Ok(None);
            };
            match register_catalog::table_id(store, sup, schema, name)? {
                Some(id) => CollectionId(id),
                None => return Ok(None),
            }
        } else {
            let Some(b) = self.store()?.get(&name_key_in(named, name))? else {
                return Ok(None);
            };
            if b.len() != 4 {
                return Err(corrupt("collection-name mapping"));
            }
            CollectionId(u32::from_be_bytes(b.try_into().unwrap()))
        };
        // The identity check reads through the live-only funnel by default;
        // the drop path reads the same record whatever its state.
        let c = if include_dropping {
            self.catalog_any(id)?
        } else {
            self.catalog(id)?
        };
        if c.name != name || c.schema.as_deref() != named {
            return Err(corrupt("collection-name identity"));
        }
        Ok(Some(id))
    }
    /// True when `schema` is `public` or a named schema this database holds.
    pub fn schema_exists(&self, schema: &str) -> Result<bool> {
        if schema == PUBLIC_SCHEMA {
            return Ok(true);
        }
        if schema.is_empty() || schema.as_bytes().contains(&SCHEMA_MARK) {
            return Ok(false);
        }
        if let Some(sup) = &self.supportive {
            return Ok(register_catalog::schema_id(self.store()?, sup, Some(schema))?.is_some());
        }
        Ok(self.store()?.get(&schema_key(schema))?.is_some())
    }
    /// `CREATE SCHEMA`: one record, and [`SCHEMA_FEATURE`] in the same
    /// transaction. O(1).
    pub fn create_schema(&mut self, schema: &str) -> Result<()> {
        // A refusal leaves no write pending: the checks run before the
        // write is opened.
        self.ready_write()?;
        check_schema_name(schema)?;
        if schema.as_bytes().contains(&SCHEMA_MARK) {
            return Err(invalid("a schema name is UTF-8"));
        }
        if self.schema_exists(schema)? {
            return Err(Error::AlreadyExists);
        }
        self.user_write()?;
        let result = (|| {
            self.enable_logical_feature(SCHEMA_FEATURE)?;
            if let Some(mut sup) = self.supportive.take() {
                let r = self
                    .writer()
                    .and_then(|w| register_catalog::create_schema(w, &mut sup, schema));
                self.supportive = Some(sup);
                return r;
            }
            self.writer()?.put(&schema_key(schema), &[])?;
            Ok(())
        })();
        self.finish(result)
    }
    /// `DROP SCHEMA` (RESTRICT): the record, once no collection is in it. A
    /// schema that still holds one is refused, naming it -- the caller drops
    /// its collections first, each through the bounded drop. The feature bit
    /// stays: it is monotone.
    pub fn drop_schema(&mut self, schema: &str) -> Result<()> {
        self.ready_write()?;
        if schema == PUBLIC_SCHEMA {
            return Err(invalid("schema `public` cannot be dropped"));
        }
        if !self.schema_exists(schema)? {
            return Err(invalid(format!("schema `{schema}` does not exist")));
        }
        if let Some(sup) = &self.supportive {
            let store = self.store()?;
            let id = register_catalog::schema_id(store, sup, Some(schema))?
                .ok_or_else(|| corrupt("schema nIDX"))?;
            if let Some((held, _)) = register_catalog::names(store, sup, crate::supportive::schema::NAME_TABLE, id)?.first() {
                return Err(invalid(format!(
                    "schema `{schema}` still holds `{held}`: drop its collections first (DROP SCHEMA ... CASCADE is not built)"
                )));
            }
            self.user_write()?;
            let mut sup = self.supportive.take().unwrap();
            let r = self
                .writer()
                .and_then(|w| register_catalog::drop_schema(w, &mut sup, schema, id));
            self.supportive = Some(sup);
            return self.finish(r);
        }
        let mut prefix = schema_key(schema);
        prefix.push(SCHEMA_MARK);
        if let Some(row) = self.store()?.range(&prefix)?.next() {
            let (k, _) = row?;
            if k.starts_with(&prefix) {
                let held = String::from_utf8_lossy(&k[prefix.len()..]).into_owned();
                return Err(invalid(format!(
                    "schema `{schema}` still holds `{held}`: drop its collections first (DROP SCHEMA ... CASCADE is not built)"
                )));
            }
        }
        self.user_write()?;
        let result = (|| {
            self.writer()?.delete(&schema_key(schema))?;
            Ok(())
        })();
        self.finish(result)
    }
    /// Every schema: `public` and each named one, in name order. Bounded by
    /// the number of schemas and collections, which the catalog bounds.
    pub fn list_schemas(&self) -> Result<Vec<String>> {
        let mut out = vec![PUBLIC_SCHEMA.to_owned()];
        if let Some(sup) = &self.supportive {
            for (name, _) in register_catalog::names(self.store()?, sup, crate::supportive::schema::NAME_SCHEMA, 0)? {
                out.push(name);
            }
            out.sort();
            return Ok(out);
        }
        let prefix = [0x10u8, SCHEMA_MARK];
        for row in self.store()?.range(&prefix)? {
            let (k, _) = row?;
            if !k.starts_with(&prefix) {
                break;
            }
            if let NameEntry::Schema(schema) = parse_name_key(&k)? {
                out.push(schema.to_owned());
            }
        }
        out.sort();
        Ok(out)
    }
    /// Every collection as `(schema, name)`, public ones first, in key order.
    pub fn list_qualified_collections(&self) -> Result<Vec<(String, String)>> {
        let prefix = [0x10u8];
        let mut out = Vec::new();
        if let Some(sup) = &self.supportive {
            let store = self.store()?;
            for (name, _) in register_catalog::names(store, sup, crate::supportive::schema::NAME_TABLE, 0)? {
                out.push((PUBLIC_SCHEMA.to_owned(), name));
            }
            let mut schemas = register_catalog::names(store, sup, crate::supportive::schema::NAME_SCHEMA, 0)?;
            schemas.sort();
            for (schema, id) in schemas {
                for (name, _) in register_catalog::names(store, sup, crate::supportive::schema::NAME_TABLE, id)? {
                    out.push((schema.clone(), name));
                }
            }
            return Ok(out);
        }
        for row in self.store()?.range(&prefix)? {
            let (k, _) = row?;
            if !k.starts_with(&prefix) {
                break;
            }
            if let NameEntry::Table { schema, name } = parse_name_key(&k)? {
                out.push((schema.unwrap_or(PUBLIC_SCHEMA).to_owned(), name.to_owned()));
            }
        }
        Ok(out)
    }
    /// Every collection name the catalog holds, in key order.
    ///
    /// The name keyspace (tag `0x10`, `name_key`) is one entry per collection
    /// and nothing else, so this is a walk of the catalog and not of a single
    /// row. It is bounded by the number of collections, which the catalog
    /// bounds; it reads no row and opens no index.
    pub fn list_collections(&self) -> Result<Vec<String>> {
        // Public names are every `0x10` key BEFORE the first `0xFF`, which
        // opens the named schemas; the walk stops there.
        let prefix = [0x10u8];
        let mut out = Vec::new();
        if let Some(sup) = &self.supportive {
            let names = register_catalog::names(self.store()?, sup, crate::supportive::schema::NAME_TABLE, 0)?;
            return Ok(names.into_iter().map(|(n, _)| n).collect());
        }
        for row in self.store()?.range(&prefix)? {
            let (k, _) = row?;
            if !k.starts_with(&prefix) || k.get(1) == Some(&SCHEMA_MARK) {
                break;
            }
            match std::str::from_utf8(&k[1..]) {
                Ok(name) => out.push(name.to_owned()),
                Err(_) => return Err(corrupt("collection-name encoding")),
            }
        }
        Ok(out)
    }
    pub fn collection_info(&self, id: CollectionId) -> Result<CollectionInfo> {
        let c = self.catalog(id)?;
        let mut layout = self.layout(c.layout)?.as_ref().clone();
        layout.fields.remove(0);
        Ok(CollectionInfo {
            id,
            name: c.name,
            layout,
            timestamps: c.timestamps,
            declared: c.declared,
            rules: c.rules,
            schema: c.schema.unwrap_or_else(|| PUBLIC_SCHEMA.to_owned()),
            key: c.key,
        })
    }
    /// Record how collection `c`'s key is declared ([`KeySpec`]): the named
    /// PRIMARY KEY column and/or the key's DEFAULT generator. Sets
    /// [`KEY_SPEC_FEATURE`] in the same transaction.
    pub fn set_key_spec(&mut self, c: CollectionId, spec: KeySpec) -> Result<()> {
        self.user_write()?;
        let mut catalog = self.catalog(c)?;
        if let Some(column) = &spec.column {
            let layout = self.layout(catalog.layout)?;
            match layout.fields.iter().find(|(n, _)| n == column) {
                Some((_, Kind::Text)) => {}
                Some(_) => return Err(invalid(format!("PRIMARY KEY column `{column}` is not TEXT"))),
                None => return Err(invalid(format!("PRIMARY KEY names `{column}`, a column the table has not got"))),
            }
        }
        if let Some(default) = &spec.default {
            if matches!(default, DefaultValue::Now) {
                return Err(invalid("DEFAULT now() on the key: a key is text, and now() is an instant"));
            }
            if matches!(default, DefaultValue::Constant(_)) {
                return Err(invalid(
                    "a constant DEFAULT on the key: every row would take the same key; use ulid(), uuid4() or uuid5()",
                ));
            }
        }
        catalog.key = Some(spec);
        let result = (|| {
            self.enable_logical_feature(KEY_SPEC_FEATURE)?;
            self.persist_catalog(&catalog)
        })();
        self.finish(result)
    }
    /// A new key for collection `c` from its declared key DEFAULT, or `None`
    /// when it declares none.
    pub fn mint_key(&self, c: CollectionId) -> Result<Option<String>> {
        let Some(default) = self.catalog(c)?.key.and_then(|k| k.default) else {
            return Ok(None);
        };
        column_rules::mint(&default, self.clock.unix_micros()).map(Some)
    }
    /// Fill the column DEFAULTs of a proposed row of collection `c`, then
    /// refuse it if a NOT NULL column is still MISSING or NULL -- what
    /// `insert` does to a row before it is written. An upsert's `EXCLUDED`
    /// is this proposed row, defaults included, as in PostgreSQL.
    pub fn fill_column_defaults(&self, c: CollectionId, doc: &mut Value) -> Result<()> {
        let catalog = self.catalog(c)?;
        if catalog.rules.is_empty() {
            return Ok(());
        }
        self.apply_column_rules(&catalog, doc)
    }

    /// Refuse a row whose entity foreign key names no row of the referenced
    /// table -- PostgreSQL's `23503 foreign_key_violation`, in its words
    /// (0.20). A MISSING or NULL value references nothing and is the NOT NULL
    /// concern, not this one; a present value must name a row of the target by
    /// its external key, which is one mapping lookup, never a scan.
    pub(crate) fn apply_foreign_keys(&self, c: &Catalog, doc: &Value) -> Result<()> {
        for (field, rule) in &c.rules {
            let Some(target_name) = &rule.references else {
                continue;
            };
            let value = match doc.get(field) {
                None | Some(Value::Null) => continue,
                Some(value) => value,
            };
            let schema = c.schema.as_deref().unwrap_or(PUBLIC_SCHEMA);
            let violation = |why: String| Error::Constraint {
                sqlstate: "23503",
                message: format!(
                    "insert or update on table \"{}\" violates foreign key on column \"{field}\": {why}",
                    c.name
                ),
            };
            let Some(key) = value.as_str() else {
                return Err(violation(format!(
                    "a foreign key names a row by its external key, which is TEXT, and this value is {value}"
                )));
            };
            let Some(target) = self.collection_in(schema, target_name)? else {
                return Err(violation(format!(
                    "the referenced table \"{target_name}\" does not exist"
                )));
            };
            if self.store()?.get(&mapping_key(target, key))?.is_none() {
                return Err(violation(format!(
                    "key ({field})=({key}) is not present in table \"{target_name}\""
                )));
            }
        }
        Ok(())
    }
    pub fn alter_collection(
        &mut self,
        id: CollectionId,
        fields: Vec<(String, Kind)>,
    ) -> Result<u64> {
        // A declared pair names a field of the collection, so a rewrite that
        // REMOVES that field drops its pair with it -- otherwise
        // `ALTER TABLE ... DROP COLUMN born_ts` would be refused by the
        // check below for naming a field the new layout no longer has.
        let declared: Vec<(String, String)> = self
            .catalog(id)?
            .declared
            .into_iter()
            .filter(|(field, _)| fields.iter().any(|(n, _)| n == field))
            .collect();
        self.alter_collection_declared(id, fields, declared)
    }
    /// The layout rewrite, carrying the COLUMN RULES of the surviving fields
    /// and replacing the declared spellings. A rule is a name beside a FIELD,
    /// so a rewrite that removes the field drops its rule with it; a caller
    /// that RENAMES a column passes the rules spelled with the new name, and
    /// the rule follows the column.
    pub fn alter_collection_rules(
        &mut self,
        id: CollectionId,
        fields: Vec<(String, Kind)>,
        declared: Vec<(String, String)>,
        rules: Vec<(String, ColumnRule)>,
    ) -> Result<u64> {
        self.ready_write()?;
        let mut c = self.catalog(id)?;
        for (field, _) in &declared {
            if !fields.iter().any(|(n, _)| n == field) {
                return Err(invalid("a declared type names a field of the collection"));
            }
        }
        column_rules::check_rules(&fields, &rules)?;
        c.declared = declared;
        c.rules = rules;
        let (next_c, next_l) = self.header()?;
        let layout = Self::make_layout(next_l, fields, c.timestamps)?;
        self.validate_indexed_layout(id, &layout)?;
        let after = next_l
            .checked_add(1)
            .ok_or_else(|| invalid("layout IDs exhausted"))?;
        c.layout = next_l;
        let result = (|| {
            if !c.declared.is_empty() {
                self.enable_logical_feature(DECLARED_FEATURE)?;
            }
            if !c.rules.is_empty() {
                self.enable_logical_feature(column_rules::COLUMN_RULES_FEATURE)?;
            }
            if column_rules::has_constant(&c.rules) {
                self.enable_logical_feature(column_rules::CONSTANT_DEFAULT_FEATURE)?;
            }
            self.persist_layout(&layout, id)?;
            self.persist_catalog(&c)?;
            self.write_header(next_c, after)?;
            Ok(u64::from(next_l))
        })();
        self.finish(result)
    }
    /// The same rewrite, replacing the DECLARED spellings too. See
    /// [`CollectionInfo::declared`]: `ALTER TABLE ... ADD COLUMN c
    /// TIMESTAMPTZ` has to record that the new `Kind::Int` column holds
    /// microseconds, and the pairs live in the same descriptor the layout
    /// pointer does, so they are rewritten in the same commit.
    pub fn alter_collection_declared(
        &mut self,
        id: CollectionId,
        fields: Vec<(String, Kind)>,
        declared: Vec<(String, String)>,
    ) -> Result<u64> {
        let rules: Vec<(String, ColumnRule)> = self
            .catalog(id)?
            .rules
            .into_iter()
            .filter(|(field, _)| fields.iter().any(|(n, _)| n == field))
            .collect();
        self.alter_collection_rules(id, fields, declared, rules)
    }
    fn write_sequence(&mut self, c: CollectionId, next: u64) -> Result<()> {
        if self.supportive.is_some() {
            let key = crate::supportive::schema::sequence_key(u64::from(c.0));
            let line = crate::supportive::schema::line(b"NEXT", 1, crate::supportive::schema::NEXT_ROW as u32);
            return self.entry_put(&key, line, &[], &next.to_be_bytes());
        }
        let b = packet(COUNTER_MAGIC, &next.to_be_bytes())?;
        for i in 0..3 {
            self.writer()?.put(&replica_key(2, c.0, i), &b)?;
        }
        Ok(())
    }
    fn flush_sequence(&mut self) -> Result<()> {
        if let Some(s) = self.sequence.take() {
            if self.supportive.is_none() {
                self.write_sequence(s.collection, s.next)?;
            } else {
                if s.dirty {
                    self.write_sequence(s.collection, s.reserved)?;
                }
                self.row_id_pending.insert(s.collection, (s.next, s.reserved));
            }
        }
        Ok(())
    }
    fn allocate(&mut self, c: CollectionId) -> Result<EntityId> {
        if !self.sequence.as_ref().is_some_and(|s| s.collection == c) {
            self.flush_sequence()?;
            let (next, reserved) = match self.row_id_pending.get(&c).or_else(|| self.row_id_blocks.get(&c)) {
                Some(block) => *block,
                None => {
                    let next = self.read_sequence(c)?;
                    (next, next)
                }
            };
            self.sequence = Some(Sequence {
                collection: c,
                next,
                reserved,
                dirty: false,
            });
        }
        let register = self.supportive.is_some();
        let s = self.sequence.as_mut().unwrap();
        if register && s.next >= s.reserved {
            s.reserved = s
                .next
                .checked_add(ROW_ID_BLOCK)
                .ok_or_else(|| invalid("entity sequence exhausted"))?;
            s.dirty = true;
        }
        let sequence = s.next;
        s.next = sequence
            .checked_add(1)
            .ok_or_else(|| invalid("entity sequence exhausted"))?;
        let id = EntityId {
            collection: c,
            sequence,
        };
        self.note_allocated(id);
        Ok(id)
    }
    /// One past the highest sequence this collection has ever handed out,
    /// read without allocating one. Every entity the collection has ever
    /// held -- live or since deleted -- has a sequence below this, so it
    /// bounds a per-sequence structure (a query's range bitmap) sized before
    /// any row is read, with no scan.
    ///
    /// The durable counter (`write_sequence`) is the source of truth across
    /// handles; a handle with its own uncommitted allocation in flight for
    /// this collection (`self.sequence`) is ahead of that counter until its
    /// next commit, so it is checked first, matching what `allocate` itself
    /// would hand out next.
    pub(super) fn collection_span(&self, c: CollectionId) -> Result<u64> {
        if let Some(s) = self.sequence.as_ref().filter(|s| s.collection == c) {
            return Ok(s.next);
        }
        if let Some((next, _)) = self.row_id_pending.get(&c).or_else(|| self.row_id_blocks.get(&c)) {
            return Ok(*next);
        }
        self.read_sequence(c)
    }
    /// Extend this collection's allocated range to cover a just-handed-out
    /// identity. `allocate` is the only place sequences are handed out and it
    /// hands them out in order, so the range never needs to grow downwards.
    fn note_allocated(&mut self, id: EntityId) {
        let e = self.allocated.entry(id.collection).or_insert(Allocated {
            live_from: id.sequence,
            next: id.sequence,
            deleted: BTreeSet::new(),
        });
        e.next = e.next.max(id.sequence.saturating_add(1));
    }
    /// Take a deleted row out of the provable set. This is the ONLY row-delete
    /// site in the engine, and forgetting here is what lets
    /// `endpoint_known_live` read the range as "the row is there".
    fn note_deleted(&mut self, id: EntityId) {
        let Some(e) = self.allocated.get_mut(&id.collection) else {
            return;
        };
        if id.sequence < e.live_from || id.sequence >= e.next {
            return;
        }
        e.deleted.insert(id.sequence);
        if e.deleted.len() > DELETED_IDENTITIES {
            let highest = e.deleted.iter().next_back().copied().unwrap_or(e.live_from);
            e.live_from = highest.saturating_add(1);
            e.deleted.clear();
        }
    }
    /// True when this handle wrote the endpoint's row and has not deleted it.
    /// `allocate` records the identity, `write_entity` writes its row in the
    /// same poisoned-on-error closure, `delete` records the removal, and a
    /// rollback clears the map -- so a sequence inside the live range means
    /// the row is on the tree and a `get` to confirm it is a read that already
    /// knows its own answer.
    ///
    /// The upper bound is not decoration. A sequence at or above `next` was
    /// never handed out, so nothing wrote its row, and reading the range
    /// without it would report a row that is not there as live.
    pub(super) fn endpoint_known_live(&self, id: EntityId) -> bool {
        self.allocated.get(&id.collection).is_some_and(|e| {
            (e.live_from..e.next).contains(&id.sequence)
                // A handle that has deleted nothing asks nothing. The probe is
                // for the exceptions, and most writers have none.
                && (e.deleted.is_empty() || !e.deleted.contains(&id.sequence))
        })
    }
    /// True when the forward/reverse probe before writing this edge cannot
    /// report anything, because one of its endpoints is a row this handle
    /// allocated.
    ///
    /// SACRIFICE (Law 4), widened from "and no edge with this key written on
    /// it since": the probe's whole product is a corruption report about a
    /// pair this call is on its way to overwrite, and on a handle-allocated
    /// endpoint the only bytes it could read are ones this same handle wrote
    /// in this session, already checksummed on the way in (Law 5). Tracking
    /// which keys those were cost a list per identity and a bound on how many
    /// identities could be tracked at all; the report it bought back is one
    /// `src/collections/verification.rs`'s `verify_actual` still produces.
    /// What is lost is an early warning on this engine's own fresh writes,
    /// not a repair and not a refusal.
    pub(super) fn edge_provably_absent(&self, key: EdgeKey) -> bool {
        self.endpoint_known_live(key.source) || self.endpoint_known_live(key.destination)
    }
    fn validate_document(&self, c: &Catalog, key: &str, doc: &Value) -> Result<()> {
        if key.is_empty() || key.len() > 1024 {
            return Err(invalid("external key must contain 1..1024 UTF-8 bytes"));
        }
        let obj = doc
            .as_object()
            .ok_or_else(|| invalid("document/patch must be an object"))?;
        if obj
            .keys()
            .any(|k| reserved(k) || (c.timestamps && matches!(k.as_str(), CREATED | UPDATED)))
        {
            return Err(invalid("caller supplied managed/reserved field"));
        }
        Ok(())
    }
    pub fn put(&mut self, c: CollectionId, key: &str, doc: &Value) -> Result<EntityId> {
        self.user_write()?;
        let catalog = self.catalog(c)?;
        refuse_row_in_edge_table(&catalog)?;
        self.validate_document(&catalog, key, doc)?;
        let old = self.load_entity(c, key, true, false)?;
        self.write_entity(&catalog, key, doc.clone(), old)
    }
    /// SQL's `INSERT`: [`Database::put`] of a NEW row. A key that is already
    /// taken is `23505` (unique_violation), raised before anything is
    /// written, as PostgreSQL raises it; `put` stays the call that writes
    /// whatever row is at the key.
    pub fn insert(&mut self, c: CollectionId, key: &str, doc: &Value) -> Result<EntityId> {
        self.user_write()?;
        let catalog = self.catalog(c)?;
        refuse_row_in_edge_table(&catalog)?;
        self.validate_document(&catalog, key, doc)?;
        if self.load_entity(c, key, true, false)?.is_some() {
            return Err(Error::Constraint {
                sqlstate: "23505",
                message: format!(
                    "duplicate key value violates the primary key of `{}`: Key (_key)=({key}) already exists",
                    catalog.name
                ),
            });
        }
        self.write_entity(&catalog, key, doc.clone(), None)
    }
    pub fn update(&mut self, c: CollectionId, key: &str, patch: &Value) -> Result<EntityId> {
        self.user_write()?;
        let catalog = self.catalog(c)?;
        refuse_row_in_edge_table(&catalog)?;
        self.validate_document(&catalog, key, patch)?;
        let old = self
            .load_entity(c, key, true, true)?
            .ok_or(Error::NotFound("entity"))?;
        let mut doc = old.entity.document.clone();
        for (k, v) in patch.as_object().unwrap() {
            doc.as_object_mut().unwrap().insert(k.clone(), v.clone());
        }
        self.write_entity(&catalog, key, doc, Some(old))
    }
    fn write_entity(
        &mut self,
        c: &Catalog,
        key: &str,
        mut doc: Value,
        old: Option<LoadedEntity>,
    ) -> Result<EntityId> {
        let layout = self.layout(c.layout)?;
        if c.timestamps {
            let now = self.clock.unix_seconds();
            if now < 0 {
                return Err(invalid("clock predates Unix epoch"));
            }
            let created = old.as_ref().map_or(Ok(now), |e| {
                e.entity.document[CREATED]
                    .as_i64()
                    .ok_or_else(|| corrupt("managed creation time"))
            })?;
            let previous = old.as_ref().map_or(Ok(now), |e| {
                e.entity.document[UPDATED]
                    .as_i64()
                    .ok_or_else(|| corrupt("managed update time"))
            })?;
            doc[CREATED] = Value::from(created);
            doc[UPDATED] = Value::from(now.max(created).max(previous));
        }
        if !c.rules.is_empty() {
            self.apply_column_rules(c, &mut doc)?;
            self.apply_foreign_keys(c, &doc)?;
        }
        doc[KEY_FIELD] = Value::from(key);
        let encoded = encode_dense_v3(&layout, &doc).map_err(invalid)?;
        if let Some(l) = self.limits {
            if encoded.row.len() + 32 > l.record_bytes as usize
                || encoded
                    .vectors
                    .iter()
                    .any(|(_, v)| v.len() + 40 > l.record_bytes as usize)
            {
                return Err(invalid("encoded entity exceeds a configured record limit"));
            }
        }
        let result = (|| {
            let id = if let Some(e) = &old {
                e.entity.id
            } else {
                self.allocate(c.id)?
            };
            self.maintain_indexes(
                id,
                old.as_ref().map(|e| &e.entity.document),
                Some(&doc),
                Some((&layout, &encoded.vectors)),
            )?;
            // Sidecar identity is the physical field ordinal. Compare exact
            // encoded bytes, including float sign bits, across layout versions.
            // Only removed slots need deletes; replacements are ordinary puts.
            if let Some(e) = &old {
                for (field, _) in &e.vectors {
                    if !encoded.vectors.iter().any(|(f, _)| f == field) {
                        self.writer()?.delete(&vector_key(id, *field))?;
                    }
                }
            }
            for (field, bytes) in &encoded.vectors {
                let unchanged = old
                    .as_ref()
                    .is_some_and(|e| e.vectors.iter().any(|(f, b)| f == field && b == bytes));
                if !unchanged {
                    self.writer()?.put(&vector_key(id, *field), bytes)?;
                }
            }
            self.writer()?.put(&row_key(id), &encoded.row)?;
            if old.is_none() {
                self.writer()?
                    .put(&mapping_key(c.id, key), &ordered(id.sequence))?;
                // A NEW row. A REPLACE writes the same row key and changes no
                // count, which is why this sits inside the same branch the
                // mapping does.
                self.note_row_inserted(c.id)?;
            }
            Ok(id)
        })();
        self.finish(result)
    }
    pub fn get(&self, c: CollectionId, key: &str) -> Result<Option<Entity>> {
        Ok(self.load_entity(c, key, false, true)?.map(|e| e.entity))
    }
    fn load_entity(
        &self,
        c: CollectionId,
        key: &str,
        capture_vectors: bool,
        render_vectors: bool,
    ) -> Result<Option<LoadedEntity>> {
        self.catalog(c)?;
        let Some(b) = self.store()?.get(&mapping_key(c, key))? else {
            return Ok(None);
        };
        let mut at = 0;
        let sequence = read_ordered(&b, &mut at)?;
        if at != b.len() || sequence == 0 {
            return Err(corrupt("external-key mapping"));
        }
        let id = EntityId {
            collection: c,
            sequence,
        };
        let row = self
            .store()?
            .get(&row_key(id))?
            .ok_or_else(|| corrupt("external key points to missing entity"))?;
        let mut vectors = Vec::new();
        let e = self.decode_with_vectors(
            id,
            &row,
            capture_vectors.then_some(&mut vectors),
            render_vectors,
        )?;
        if e.key != key {
            return Err(corrupt("external-key identity mismatch"));
        }
        Ok(Some(LoadedEntity { entity: e, vectors }))
    }
    pub fn get_by_id(&self, id: EntityId) -> Result<Option<Entity>> {
        self.catalog(id.collection)?;
        self.store()?
            .get(&row_key(id))?
            .map(|b| self.decode_entity(id, &b))
            .transpose()
    }
    fn decode_entity(&self, id: EntityId, b: &[u8]) -> Result<Entity> {
        self.decode_with_vectors(id, b, None, true)
    }
    fn decode_with_vectors(
        &self,
        id: EntityId,
        b: &[u8],
        mut vectors: Option<&mut VectorCells>,
        render_vectors: bool,
    ) -> Result<Entity> {
        let l = self.layout(layout_id(b)?)?;
        let mut doc = crate::dense_v3::decode_with_vector_values(&l, b, |field, dim| {
            let bytes = self
                .store()?
                .get(&vector_key(id, field))?
                .ok_or("missing vector sidecar")?;
            let value = if render_vectors {
                Some(crate::vector_json(&bytes, dim)?)
            } else {
                crate::visit_vector(&bytes, dim, |_| {})?;
                None
            };
            if let Some(out) = vectors.as_mut() {
                out.push((field, bytes));
            }
            Ok(value)
        })
        .map_err(corrupt)?;
        if self.supportive.is_some() && l.fields.iter().any(|(n, _)| columns::is_retired(n)) {
            if let Some(object) = doc.as_object_mut() {
                object.retain(|name, _| !columns::is_retired(name));
            }
        }
        let key = doc
            .as_object_mut()
            .ok_or_else(|| corrupt("entity object"))?
            .remove(KEY_FIELD)
            .and_then(|v| v.as_str().map(str::to_owned))
            .ok_or_else(|| corrupt("missing external key"))?;
        Ok(Entity {
            id,
            key,
            document: doc,
        })
    }
    /// The first row that holds `key` in an entity foreign key pointing at
    /// collection `c`, as `(table, column)`, or `None` when nothing references
    /// it -- the RESTRICT check the delete path runs before removing a row.
    ///
    /// Each referencing column has an automatic scalar index (its value is a
    /// key, which the automatic btree holds), so the check seeks that index for
    /// `key`, never scanning the table's rows. The catalog is small, so walking
    /// its collections to find the referrers is bounded by the schema, not by
    /// any table's size.
    pub(crate) fn referencing_row(&self, c: CollectionId, key: &str) -> Result<Option<(String, String)>> {
        let encoded = crate::scalar_key::encode(&Kind::Text, Some(&Value::from(key)))?;
        for (schema, name) in self.list_qualified_collections()? {
            let Some(cid) = self.collection_in(&schema, &name)? else {
                continue;
            };
            let cat = self.catalog(cid)?;
            if cat.rules.iter().all(|(_, rule)| rule.references.is_none()) {
                continue;
            }
            let rschema = cat.schema.as_deref().unwrap_or(PUBLIC_SCHEMA);
            let indexes = self.list_indexes(cid)?;
            for (field, rule) in &cat.rules {
                let Some(target) = &rule.references else {
                    continue;
                };
                if self.collection_in(rschema, target)? != Some(c) {
                    continue;
                }
                let Some(info) = indexes.iter().find(|ix| {
                    ix.family == IndexFamily::Scalar && ix.field == *field && ix.expression.is_none()
                }) else {
                    // Without the automatic index the only honest check is a
                    // scan, which the stop rule forbids; a foreign key keeps
                    // its index, so this is a refusal to proceed, not damage.
                    return Err(invalid(format!(
                        "the foreign key `{field}` of `{name}` has no scalar index to seek; its delete-RESTRICT check needs one"
                    )));
                };
                let mut prefix = catalog::ikey(catalog::SCALAR, info.id);
                prefix.extend_from_slice(&encoded);
                if let Some(range) = self.index_range(info, &prefix)? {
                    if let Some(row) = range.into_iter().next() {
                        let (k, _) = row?;
                        if k.starts_with(&prefix) {
                            return Ok(Some((name.clone(), field.clone())));
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    pub fn delete(&mut self, c: CollectionId, key: &str) -> Result<bool> {
        self.user_write()?;
        let Some(e) = self.load_entity(c, key, true, false)? else {
            return Ok(false);
        };
        // RESTRICT (the SQL default): a row another row still names by a foreign
        // key cannot be deleted, as PostgreSQL's 23503.
        if let Some((table, column)) = self.referencing_row(c, key)? {
            return Err(Error::Constraint {
                sqlstate: "23503",
                message: format!(
                    "delete on table \"{}\" violates foreign key: the row keyed \"{key}\" is still referenced by column \"{column}\" of table \"{table}\"",
                    self.catalog(c)?.name
                ),
            });
        }
        let result = (|| {
            self.cascade_graph_delete(e.entity.id)?;
            self.maintain_indexes(e.entity.id, Some(&e.entity.document), None, None)?;
            for (field, _) in e.vectors {
                self.writer()?.delete(&vector_key(e.entity.id, field))?;
            }
            self.writer()?.delete(&row_key(e.entity.id))?;
            self.writer()?.delete(&mapping_key(c, key))?;
            self.note_deleted(e.entity.id);
            self.note_row_removed(e.entity.id)?;
            Ok(true)
        })();
        self.finish(result)
    }
    /// Stable ID order, exclusive cursor. Holds no collection-sized row vector.
    pub fn scan(&self, c: CollectionId, after: Option<EntityId>) -> Result<Scan<'_>> {
        self.catalog(c)?;
        if after.is_some_and(|id| id.collection != c) {
            return Err(invalid("cursor belongs to another collection"));
        }
        let start = after.map(row_key).unwrap_or_else(|| prefix(0x40, c));
        Ok(Scan {
            db: self,
            inner: self.store()?.range(&start)?,
            prefix: prefix(0x40, c),
            after,
            done: false,
        })
    }
    /// One atomic transaction, durable under this database's `SyncMode` and
    /// published to every snapshot opened afterwards. The committed WAL is
    /// folded into the data file by `checkpoint`, automatically once it
    /// reaches 4 MiB (or half the remaining allowance) and no reader holds a
    /// slot.
    pub fn commit(&mut self) -> Result<()> {
        self.ready_write()?;
        self.user_writes_pending = false;
        // The endpoint-key memo describes ONE transaction and this is its
        // end; see the field.
        self.endpoint_written.clear();
        let r = (|| {
            self.flush_sequence()?;
            // One tree put per touched collection, into the same transaction
            // as the rows it counts, before the barrier. See `row_count.rs`.
            self.flush_row_counts()?;
            // The edge-id allocator, once, beside the ids it handed out.
            self.flush_edge_id_allocator()?;
            self.writer()?.commit()?;
            // Published: what this transaction reserved and handed out is the
            // file's now.
            let pending = std::mem::take(&mut self.row_id_pending);
            self.row_id_blocks.extend(pending);
            Ok(())
        })();
        self.finish(r)
    }
    /// Fold committed pages into the data file and reset the WAL. Requires a
    /// committed handle. `Ok(false)` means a live reader (any process) holds a
    /// slot and the fold is deferred; committed data is unaffected either way.
    pub fn checkpoint(&mut self) -> Result<bool> {
        self.ready_write()?;
        if self.sequence.is_some() || self.store.is_dirty() {
            return Err(invalid("checkpoint requires commit"));
        }
        let r = self.writer()?.checkpoint();
        self.finish(r.map_err(Error::from))
    }
    /// Discard the uncommitted working tree in place by re-inspecting the
    /// durable files, exactly as a reopen would. Live snapshots are untouched.
    /// After an I/O error, publication may be uncertain: a commit frame that
    /// became durable before its barrier failed is reported as committed.
    pub fn rollback(&mut self) -> Result<()> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        self.sequence = None;
        self.row_id_pending.clear();
        self.edge_id_block = None;
        *self.catalog_cache.borrow_mut() = None;
        *self.bound_edge_types.borrow_mut() = None;
        *self.bag_maps.borrow_mut() = None;
        self.edge_drop_cursor = None;
        *self.layout_cache.borrow_mut() = None;
        self.graph_header_cache.set(None);
        self.index_cache.borrow_mut().clear();
        self.text_runs_cache.borrow_mut().clear();
        self.index_descriptors_changed();
        // A rollback rewinds the allocator, so a sequence handed out before it
        // can be handed out again. Everything the map claims about those ids
        // was learned in the discarded transaction; drop the lot.
        self.allocated.clear();
        // The deltas were counting rows this rollback is discarding.
        self.discard_row_counts();
        self.user_writes_pending = false;
        // A rollback discards the working tree, so there is nothing for an
        // open bulk scope to commit and no caller left to close it: the
        // counter goes back to zero with the rows it was batching.
        self.bulk_depth = 0;
        self.dropping = None;
        // The emptiness answer and the backfill cursor were both learned in
        // the discarded transaction; the header is re-read below.
        self.endpoint_state.set(None);
        self.endpoint_backfill_at = None;
        self.endpoint_backfill_seen = 0;
        self.endpoint_backfill_written = 0;
        self.endpoint_written.clear();
        // The allocator is re-read from the durable file on next use: ids
        // handed out in the discarded transaction were never published.
        self.edge_id_next = None;
        self.edge_id_dirty = false;
        self.failed = true;
        self.store.rollback()?;
        if let Some(l) = self.limits {
            self.store.install_limits(l)?;
        }
        self.failed = false;
        let validation = read_header_any(self.store.store()).and_then(|(h, sup)| {
            validate_features(self.store.store(), h.indexes, sup.as_ref())?;
            self.index_header = h.indexes;
            self.supportive = sup;
            self.dropping = drop_collection::scan_dropping(self.store.store(), h.indexes, self.supportive.as_ref())?;
            Ok(())
        });
        self.finish(validation)
    }
}
pub(crate) fn reserved(name: &str) -> bool {
    matches!(name, KEY_FIELD | "_id" | "_key" | "_collection")
}
pub(crate) fn layout_id(row: &[u8]) -> Result<u32> {
    let mut r = crate::Read { b: row, p: 0 };
    u32::try_from(r.uv().map_err(corrupt)? >> 2).map_err(corrupt)
}

pub struct Scan<'a> {
    db: &'a Database,
    inner: RangeIter<'a>,
    prefix: Vec<u8>,
    after: Option<EntityId>,
    done: bool,
}
impl Iterator for Scan<'_> {
    type Item = Result<Entity>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            match self.inner.next()? {
                Err(e) => {
                    self.done = true;
                    return Some(Err(e.into()));
                }
                Ok((k, v)) => {
                    if !k.starts_with(&self.prefix) {
                        self.done = true;
                        return None;
                    }
                    let id = match row_id(&k) {
                        Ok(id) => id,
                        Err(e) => {
                            self.done = true;
                            return Some(Err(e));
                        }
                    };
                    if self.after.is_some_and(|after| id <= after) {
                        continue;
                    }
                    let row = self.db.decode_entity(id, &v);
                    if row.is_err() {
                        self.done = true;
                    }
                    return Some(row);
                }
            }
        }
    }
}

/// Root-independent candidate decoding reuses the existing R2 recovery engine.
/// Catalog names/policies remain separate evidence; this reports numeric identity.
/// Vector-bearing rows need a candidate-aware sidecar resolver and remain raw
/// if it is unavailable, rather than fabricating a vector or current membership.
pub struct CollectionRecovery;
impl crate::recovery::RecoveryCodec for CollectionRecovery {
    fn name(&self) -> &'static str {
        "collections-dense-v3"
    }
    fn classify(&self, key: &[u8]) -> crate::recovery::RecordClass {
        use crate::recovery::RecordClass;
        if key.len() == 10 && key[..2] == [0, 240] {
            RecordClass::Layout
        } else if row_id(key).is_ok() {
            RecordClass::Entity
        } else {
            RecordClass::Other
        }
    }
    fn layout_id(&self, row: &[u8]) -> crate::Result<u64> {
        Ok(u64::from(layout_id(row)?))
    }
    fn decode(
        &self,
        layout: &Layout,
        context: crate::recovery::CandidateContext<'_>,
        row: &[u8],
    ) -> crate::Result<Value> {
        let id = row_id(context.key)?;
        let mut document = decode_dense_v3(layout, row, |_| {
            Err("candidate vector sidecar not resolved".into())
        })?;
        let key = document
            .as_object_mut()
            .ok_or("entity object")?
            .remove(KEY_FIELD)
            .ok_or("external key slot")?;
        Ok(
            serde_json::json!({"collection_id":id.collection.0,"sequence":id.sequence,"key":key,"document":document}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::{
        io::IoMode,
        page::{PageKind, PageRef},
        store::SyncMode,
    };
    use serde_json::json;
    fn cfg() -> Config {
        Config {
            budget_bytes: 1 << 20,
            io: IoMode::Buffered,
            sync: SyncMode::Full,
        }
    }
    fn setup() -> (tempfile::TempDir, Database, CollectionId, EntityId) {
        let t = tempfile::tempdir().unwrap();
        let mut db = Database::create(t.path().join("db"), cfg()).unwrap();
        let c = db
            .create_collection("c", vec![("v".into(), Kind::Vector(2))], Default::default())
            .unwrap();
        let id = db.put(c, "base", &json!({"v":[1.0,2.0],"n":1})).unwrap();
        db.commit().unwrap();
        (t, db, c, id)
    }
    #[test]
    fn scalar_update_spends_only_one_store_write() {
        let (t, mut db, c, id) = setup();
        let old = Database::open_snapshot(t.path().join("db"), cfg()).unwrap();
        db.store().unwrap().arm_write_fault(1);
        assert_eq!(db.update(c, "base", &json!({"n":2})).unwrap(), id);
        db.commit().unwrap();
        assert_eq!(
            old.get_by_id(id).unwrap().unwrap().document,
            json!({"v":[1.0,2.0],"n":1})
        );
        // The path-based reader holds only its slot: the writer can be closed
        // and reopened beside it, and it keeps serving its committed state.
        drop(db);
        let db = Database::open(t.path().join("db"), cfg()).unwrap();
        assert_eq!(
            db.get_by_id(id).unwrap().unwrap().document,
            json!({"v":[1.0,2.0],"n":2})
        );
        assert_eq!(
            old.get_by_id(id).unwrap().unwrap().document,
            json!({"v":[1.0,2.0],"n":1})
        );
    }
    #[test]
    fn replacement_compares_vector_bits_and_layout_ordinals() {
        let (t, mut db, c, id) = setup();
        db.alter_collection(
            c,
            vec![("w".into(), Kind::Vector(2)), ("v".into(), Kind::Vector(2))],
        )
        .unwrap();
        db.put(c, "base", &json!({"w":[3.0,4.0],"v":[1.0,2.0]}))
            .unwrap();
        db.commit().unwrap();
        let old = Database::open_snapshot(t.path().join("db"), cfg()).unwrap();
        db.alter_collection(
            c,
            vec![("v".into(), Kind::Vector(2)), ("w".into(), Kind::Vector(2))],
        )
        .unwrap();
        db.put(c, "base", &json!({"v":[-0.0,2.0],"w":[3.0,4.0]}))
            .unwrap();
        db.commit().unwrap();
        assert_eq!(
            old.get_by_id(id).unwrap().unwrap().document,
            json!({"w":[3.0,4.0],"v":[1.0,2.0]})
        );
        assert_eq!(
            &db.store()
                .unwrap()
                .get(&vector_key(id, 1))
                .unwrap()
                .unwrap()[..4],
            &(-0.0f32).to_le_bytes()
        );
        db.put(c, "base", &json!({"v":[0.0,2.0],"w":null})).unwrap();
        assert_eq!(
            &db.store()
                .unwrap()
                .get(&vector_key(id, 1))
                .unwrap()
                .unwrap()[..4],
            &0.0f32.to_le_bytes()
        );
        assert!(db
            .store()
            .unwrap()
            .get(&vector_key(id, 2))
            .unwrap()
            .is_none());
        db.alter_collection(c, vec![]).unwrap();
        db.put(c, "base", &json!({"n":3})).unwrap();
        assert!(db
            .store()
            .unwrap()
            .get(&vector_key(id, 1))
            .unwrap()
            .is_none());
        db.commit().unwrap();
        drop(db);
        let db = Database::open(t.path().join("db"), cfg()).unwrap();
        assert_eq!(db.get_by_id(id).unwrap().unwrap().document, json!({"n":3}));
        assert_eq!(
            old.get_by_id(id).unwrap().unwrap().document,
            json!({"w":[3.0,4.0],"v":[1.0,2.0]})
        );
    }
    #[test]
    fn missing_vector_cannot_be_hidden_by_replacement() {
        let (_t, mut db, c, id) = setup();
        db.writer().unwrap().delete(&vector_key(id, 1)).unwrap();
        assert!(db.put(c, "base", &json!({"v":[1.0,2.0],"n":2})).is_err());
    }
    #[test]
    fn mutation_vector_validation_matches_public_reads() {
        for bytes in [
            vec![],
            vec![0; 7],
            vec![0; 9],
            [f32::NAN.to_le_bytes(), 1.0f32.to_le_bytes()].concat(),
            [f32::INFINITY.to_le_bytes(), 1.0f32.to_le_bytes()].concat(),
            [f32::NEG_INFINITY.to_le_bytes(), 1.0f32.to_le_bytes()].concat(),
        ] {
            let (_t, mut db, c, id) = setup();
            db.writer()
                .unwrap()
                .put(&vector_key(id, 1), &bytes)
                .unwrap();
            let before = db.store().unwrap().get(&row_key(id)).unwrap();
            assert!(db.get(c, "base").is_err());
            assert!(db.put(c, "base", &json!({"v":[1.0,2.0]})).is_err());
            assert!(db.delete(c, "base").is_err());
            assert_eq!(db.store().unwrap().get(&row_key(id)).unwrap(), before);
        }
    }
    #[test]
    fn write_faults_never_publish_partial_multikey_changes() {
        for operation in [
            "insert",
            "replace",
            "delete",
            "alter",
            "create",
            "sequence-commit",
        ] {
            let steps = match operation {
                "insert" => 3,
                "replace" => 2,
                "delete" => 3,
                "alter" => 9,
                "create" => 13,
                _ => 3,
            };
            for fail_at in 0..steps {
                let (t, mut db, c, id) = setup();
                if operation == "sequence-commit" && db.has_column_ids() {
                    // A Register file reserves row ids in blocks: a commit
                    // inside the block writes no counter, so there is no
                    // write here for a fault to hit (`ROW_ID_BLOCK`).
                    continue;
                }
                if operation == "sequence-commit" {
                    db.put(c, "new", &json!({"v":[3.0,4.0]})).unwrap();
                }
                db.store().unwrap().arm_write_fault(fail_at);
                let r = match operation {
                    "insert" => db.put(c, "new", &json!({"v":[3.0,4.0]})).map(|_| ()),
                    "replace" => db.put(c, "base", &json!({"v":[3.0,4.0]})).map(|_| ()),
                    "delete" => db.delete(c, "base").map(|_| ()),
                    "alter" => db.alter_collection(c, vec![]).map(|_| ()),
                    "create" => db
                        .create_collection("new", vec![], Default::default())
                        .map(|_| ()),
                    _ => db.commit(),
                };
                assert!(r.is_err(), "{operation} position {fail_at}");
                assert!(db.commit().is_err());
                assert!(db.get_by_id(id).is_err());
                let old = Database::open_snapshot(t.path().join("db"), cfg()).unwrap();
                assert_eq!(
                    old.get_by_id(id).unwrap().unwrap().document,
                    json!({"v":[1.0,2.0],"n":1})
                );
                // In-place rollback beside a live reader: the reader's frames
                // are all below the last commit and stay byte-stable.
                db.rollback().unwrap();
                assert_eq!(db.scan(c, None).unwrap().count(), 1);
                assert!(db.collection("new").unwrap().is_none());
                assert_eq!(
                    db.get_by_id(id).unwrap().unwrap().document,
                    json!({"v":[1.0,2.0],"n":1})
                );
                db.put(c, "usable", &json!({})).unwrap();
                db.commit().unwrap();
                assert_eq!(old.scan(c, None).unwrap().count(), 1);
                drop(old);
            }
        }
    }
    #[test]
    fn metadata_replica_loss_and_conflict_fail_safely() {
        // A 0.18-format property: pinned to that format.
        crate::supportive::header::FORCE.with(|f| f.set(Some(false)));
        for family in 0..4 {
            for losses in 1..=3 {
                let (t, db, c, _) = setup();
                let path = db.path.clone();
                drop(db);
                let mut s = PageWalStore::open(&path, false, 1 << 20).unwrap();
                for copy in 0..losses {
                    let k = match family {
                        0 => vec![0, 0, copy],
                        1 => replica_key(1, c.0, copy),
                        2 => layout_key(1, copy),
                        _ => replica_key(2, c.0, copy),
                    };
                    let mut b = s.get(&k).unwrap().unwrap();
                    b[PAD - 1] ^= 1;
                    s.put(&k, &b).unwrap();
                }
                s.commit().unwrap();
                drop(s);
                let result = (|| -> Result<()> {
                    let mut db = Database::open(&path, cfg())?;
                    db.get(c, "base")?;
                    db.put(c, "new", &json!({}))?;
                    Ok(())
                })();
                assert_eq!(
                    result.is_ok(),
                    losses < 3,
                    "family {family}, losses {losses}"
                );
                drop(t);
            }
        }
        let (_t, db, c, _) = setup();
        let path = db.path.clone();
        let mut cat = db.catalog(c).unwrap();
        drop(db);
        cat.name = "conflict".into();
        let mut s = PageWalStore::open(&path, false, 1 << 20).unwrap();
        s.put(&replica_key(1, c.0, 1), &catalog_bytes(&cat).unwrap())
            .unwrap();
        s.commit().unwrap();
        drop(s);
        assert!(Database::open(&path, cfg())
            .unwrap()
            .get(c, "base")
            .is_err());
    }
    #[test]
    fn alter_preserves_raw_rows_and_replacement_removes_old_vectors() {
        let (_t, mut db, c, id) = setup();
        let row = db.store().unwrap().get(&row_key(id)).unwrap().unwrap();
        db.alter_collection(c, vec![]).unwrap();
        db.commit().unwrap();
        assert_eq!(db.store().unwrap().get(&row_key(id)).unwrap().unwrap(), row);
        assert!(db
            .store()
            .unwrap()
            .get(&vector_key(id, 1))
            .unwrap()
            .is_some());
        db.put(c, "base", &json!({"n":2})).unwrap();
        db.commit().unwrap();
        assert!(db
            .store()
            .unwrap()
            .get(&vector_key(id, 1))
            .unwrap()
            .is_none());
    }
    #[test]
    fn failed_rollback_validation_keeps_handle_failed() {
        let (_t, mut db, c, id) = setup();
        for i in 0..3 {
            db.writer().unwrap().put(&[0, 0, i], b"broken").unwrap();
        }
        db.writer().unwrap().commit().unwrap();
        assert!(db.rollback().is_err());
        assert!(matches!(db.get_by_id(id), Err(Error::Failed)));
        assert!(db.put(c, "bad", &json!({})).is_err());
    }
    #[test]
    fn plain_header_payload_is_the_eight_byte_form_and_future_versions_refuse() {
        // A 0.18-format property: pinned to that format.
        crate::supportive::header::FORCE.with(|f| f.set(Some(false)));
        // The PLAIN form is what a database with no logical feature in it
        // carries: a fresh file before its first collection, and every
        // preserved compatibility fixture. A database this build creates a
        // COLLECTION in carries the INDEX form, because the live row-count
        // record and its `ROW_COUNT_FEATURE` ride that creation
        // (`row_count.rs`), so the plain form is read off a fresh file here
        // and not off a populated one.
        let t = tempfile::tempdir().unwrap();
        let db = Database::create(t.path().join("plain"), cfg()).unwrap();
        let raw = db.store().unwrap().get(&[0, 0, 0]).unwrap().unwrap();
        let payload = unpack(&raw, HEADER_MAGIC).unwrap();
        assert_eq!(payload.len(), HEADER_PLAIN);
        assert_eq!(parse_header(&raw).unwrap().indexes, None);
        // And the first collection turns it into the INDEX form, once.
        let mut db = db;
        db.create_collection("t", vec![("n".into(), Kind::Int)], Default::default())
            .unwrap();
        db.commit().unwrap();
        let indexed = db.store().unwrap().get(&[0, 0, 0]).unwrap().unwrap();
        assert_eq!(&indexed[..8], INDEX_HEADER_MAGIC);
        assert_eq!(
            parse_header(&indexed).unwrap().indexes.unwrap().features,
            1 | row_count::ROW_COUNT_FEATURE
        );
        let mut future = raw.clone();
        future[6] = b'9';
        let crc = crc32c::crc32c(&future[..PAD - 4]).to_le_bytes();
        future[PAD - 4..].copy_from_slice(&crc);
        assert!(matches!(parse_header(&future), Err(Error::Unsupported(_))));
        let mut longer = packet(HEADER_MAGIC, &[1; 20]).unwrap();
        assert!(matches!(parse_header(&longer), Err(Error::Unsupported(_))));
        longer[PAD - 1] ^= 1;
        assert!(matches!(parse_header(&longer), Err(Error::Corrupt(_))));
    }
    #[test]
    fn rootless_collection_recovery_preserves_source_and_reports_vector_limit() {
        // A 0.18-format property: pinned to that format.
        crate::supportive::header::FORCE.with(|f| f.set(Some(false)));
        let (t, mut db, c, _) = setup();
        db.put(c, "scalar", &json!({"n":2})).unwrap();
        db.commit().unwrap();
        assert!(db.checkpoint().unwrap());
        // Committed after the checkpoint: this row exists only in the WAL and
        // must still be exported through the committed-WAL overlay.
        db.put(c, "tail", &json!({"n":3})).unwrap();
        db.commit().unwrap();
        let path = db.path.clone();
        drop(db);
        let file = path.join("data");
        let mut bytes = std::fs::read(&file).unwrap();
        let mut metadata_pages =
            std::collections::BTreeMap::<u8, std::collections::BTreeSet<usize>>::new();
        for (no, page) in bytes.chunks_exact_mut(4096).enumerate() {
            let p = PageRef::open(page, no as u32).unwrap();
            if p.kind() == PageKind::Interior {
                page[50] ^= 1;
                continue;
            }
            if p.kind() != PageKind::Leaf {
                continue;
            }
            for i in 0..p.nentries() {
                let cell = p.slot(i);
                let kernel::verify::DecodedRecord::Leaf { key: k, .. } =
                    kernel::verify::decode_record(cell, no as u32, PageKind::Leaf).unwrap()
                else {
                    panic!("leaf cell decoded as interior")
                };
                if k.starts_with(&[0, 0]) {
                    metadata_pages.entry(0).or_default().insert(no);
                }
                if k.starts_with(&[0, 240]) {
                    metadata_pages.entry(3).or_default().insert(no);
                }
                if matches!(k.first(), Some(1 | 2)) {
                    metadata_pages.entry(k[0]).or_default().insert(no);
                }
            }
        }
        for family in 0..4 {
            assert!(
                metadata_pages[&family].len() >= 3,
                "replicas share leaf for {family}"
            );
        }
        std::fs::write(&file, &bytes).unwrap();
        let before = ["data", "wal", "writer.lock"]
            .map(|name| std::fs::read(path.join(name)).unwrap_or_default());
        let out = t.path().join("recovered");
        let r = crate::recovery::recover_typed_candidates(
            &path,
            &out,
            &CollectionRecovery,
            Default::default(),
        )
        .unwrap();
        assert_eq!(r.decoded_records + r.unresolved_records, r.raw_records);
        assert!(r.decoded_records >= 2);
        assert!(r.unresolved_records >= 1);
        for name in ["data", "wal", "writer.lock"].into_iter().enumerate() {
            assert_eq!(
                std::fs::read(path.join(name.1)).unwrap_or_default(),
                before[name.0]
            );
        }
        let lines = std::fs::read_to_string(out.join("decoded.jsonl")).unwrap();
        let mut keys = std::collections::BTreeSet::new();
        for line in lines.lines() {
            let v: Value = serde_json::from_str(line).unwrap();
            assert_eq!(v["membership"], "candidate");
            let key = v["document"]["key"].as_str().unwrap().to_owned();
            let n = if key == "scalar" { 2 } else { 3 };
            assert_eq!(v["document"]["document"], json!({"n":n}));
            keys.insert(key);
        }
        assert_eq!(keys, ["scalar", "tail"].map(str::to_owned).into());
        let issues = std::fs::read_to_string(out.join("issues.jsonl")).unwrap();
        assert!(issues.contains("candidate vector sidecar not resolved"));
        assert!(!issues.contains("committed_wal_overlay_skipped"));
    }
    /// The one number the fixture binaries and the compatibility driver both
    /// quote. Bits 0x40 (packed text posting segments) and 0x80 (per-index
    /// B-trees) were added after the mask had stood at 63 for five families,
    /// and the fixtures kept reporting 63 until the replay caught it. Naming
    /// the mask once and asserting its value here is what stops that drift:
    /// a new family bit fails this test until every reporter is updated.
    #[test]
    fn supported_logical_feature_mask_is_the_only_definition() {
        assert_eq!(SUPPORTED_LOGICAL_FEATURES, 0x3ffffff);
        let header = |features| {
            header_bytes(HeaderInfo {
                next_collection: 1,
                next_layout: 1,
                limits: None,
                indexes: Some(IndexHeader {
                    features,
                    next: 1,
                    count: 0,
                }),
            })
            .unwrap()
        };
        // A file that declares exactly what this binary implements opens.
        assert_eq!(
            parse_header(&header(SUPPORTED_LOGICAL_FEATURES))
                .unwrap()
                .indexes
                .unwrap()
                .features,
            0x3ffffff
        );
        // A bit outside the mask is a future family: refused whole, and as
        // Unsupported rather than corruption, because the bytes are intact.
        // The probe is always the next bit above the mask. Both the vamana
        // graph (`0x8000`) and the JSON-path expression index (`0x10000`)
        // landed together, named schemas took `0x20000` and edge identity
        // `0x40000`, so the mask is contiguous through bit 18 and (edge tables
        // took `0x80000`, key declarations `0x100000`, constant defaults
        // `0x200000`, property graph definitions `0x400000`, trigram indexes
        // `0x800000`, entity foreign keys `0x1000000`) the first unclaimed bit
        // is `0x2000000`, so that is the probe.
        assert!(matches!(
            parse_header(&header(SUPPORTED_LOGICAL_FEATURES | 0x4000000)),
            Err(Error::Unsupported(m)) if m.contains("0x7ffffff")
        ));
    }
    /// Law 8 for the live row count, the same shape the declared-type bit's
    /// test has. The keyspace is new, so a binary that predates it must
    /// refuse a file that declares the bit whole, at admission, as
    /// `Unsupported` -- never read it and answer `count(*)` from a walk while
    /// leaving records it does not maintain.
    ///
    /// The older binary is spelled as the mask it carried -- this build's
    /// mask with [`row_count::ROW_COUNT_FEATURE`] taken out -- and put
    /// through the same `admit_features` decision `parse_header` makes, so
    /// the test exercises the production rule rather than a copy of it.
    #[test]
    fn a_row_count_file_is_unsupported_to_a_binary_that_predates_the_bit() {
        assert_eq!(row_count::ROW_COUNT_FEATURE, 0x2000);
        assert_eq!(
            SUPPORTED_LOGICAL_FEATURES & row_count::ROW_COUNT_FEATURE,
            0x2000
        );
        let older = SUPPORTED_LOGICAL_FEATURES & !row_count::ROW_COUNT_FEATURE;
        let written = 1 | row_count::ROW_COUNT_FEATURE;
        // This build opens the file it writes.
        admit_features(written, SUPPORTED_LOGICAL_FEATURES).unwrap();
        // The binary that predates the bit refuses it whole, and as
        // Unsupported.
        assert!(matches!(
            admit_features(written, older),
            Err(Error::Unsupported(m)) if m.contains("0x2001")
        ));
        // And a bit past every implemented family is refused by this build
        // too. `0x1000000` is entity foreign keys now, so the probe is
        // `0x2000000`.
        assert!(matches!(
            admit_features(1 | 0x4000000, SUPPORTED_LOGICAL_FEATURES),
            Err(Error::Unsupported(_))
        ));
    }
    /// A declared type is a name beside a FIELD, so dropping the field drops
    /// it -- and the feature bit that says the catalog carries one is set in
    /// the same transaction as the first pair, never by opening.
    #[test]
    fn a_declared_pair_follows_its_field_and_sets_the_feature_bit() {
        let t = tempfile::tempdir().unwrap();
        let mut db = Database::create(t.path().join("db"), cfg()).unwrap();
        // Before any declared pair, the bit is not set.
        let c = db
            .create_collection("plain", vec![("n".into(), Kind::Int)], Default::default())
            .unwrap();
        db.commit().unwrap();
        assert_eq!(
            db.index_header.map_or(0, |h| h.features) & DECLARED_FEATURE,
            0
        );
        let _ = c;
        let c = db
            .create_collection_declared(
                "evt",
                vec![("at".into(), Kind::Int), ("n".into(), Kind::Int)],
                vec![("at".into(), "TIMESTAMPTZ".into())],
                Default::default(),
            )
            .unwrap();
        db.commit().unwrap();
        assert_eq!(
            db.index_header.map_or(0, |h| h.features) & DECLARED_FEATURE,
            DECLARED_FEATURE,
            "the bit rides the first declared pair"
        );
        assert_eq!(db.collection_info(c).unwrap().declared.len(), 1);
        // Adding a column carries the pair forward.
        db.alter_collection(
            c,
            vec![
                ("at".into(), Kind::Int),
                ("n".into(), Kind::Int),
                ("extra".into(), Kind::Text),
            ],
        )
        .unwrap();
        db.commit().unwrap();
        assert_eq!(db.collection_info(c).unwrap().declared.len(), 1);
        // DROPPING the declared column drops its pair with it, rather than
        // refusing the rewrite for naming a field the new layout has not got.
        db.alter_collection(c, vec![("n".into(), Kind::Int)]).unwrap();
        db.commit().unwrap();
        assert!(db.collection_info(c).unwrap().declared.is_empty());
        // Monotone: the bit stays set, because a file that ever carried the
        // tail is still a file an older binary must refuse.
        assert_eq!(
            db.index_header.map_or(0, |h| h.features) & DECLARED_FEATURE,
            DECLARED_FEATURE
        );
        // And the pairs survive a reopen.
        drop(db);
        let db = Database::open(t.path().join("db"), cfg()).unwrap();
        assert!(db.collection_info(c).unwrap().declared.is_empty());
    }
    /// The declared-type tail is refused at ADMISSION by a binary that
    /// predates it, as `Unsupported`, not as `Corrupt` by the flags byte.
    ///
    /// The older binary is spelled as the mask it carried -- this build's
    /// mask with `DECLARED_FEATURE` taken out -- and put through the same
    /// `admit_features` decision `parse_header` makes, so the test exercises
    /// the production rule rather than a copy of it. The flags byte is the
    /// second line and is asserted beside it: it refuses the RECORD, but it
    /// reports an intact newer file as damage, which is what the bit exists
    /// to prevent (Law 8).
    #[test]
    fn a_declared_type_file_is_unsupported_to_a_binary_that_predates_the_bit() {
        assert_eq!(DECLARED_FEATURE, 0x800);
        assert_eq!(SUPPORTED_LOGICAL_FEATURES & DECLARED_FEATURE, 0x800);
        let older = SUPPORTED_LOGICAL_FEATURES & !DECLARED_FEATURE;
        let written = 1 | DECLARED_FEATURE;
        // This build opens the file it writes.
        admit_features(written, SUPPORTED_LOGICAL_FEATURES).unwrap();
        // The binary that predates the bit refuses it whole, and as
        // Unsupported.
        assert!(matches!(
            admit_features(written, older),
            Err(Error::Unsupported(m)) if m.contains("0x801")
        ));
        // Second line: the frozen flags byte. It refuses the record, but the
        // class is Corrupt, which is why it cannot be the only line.
        let record = catalog_bytes(&Catalog {
            schema: None,
            edge: None,
            key: None,
            graphs: Vec::new(),
            id: CollectionId(1),
            name: "t".into(),
            layout: 1,
            timestamps: false,
            drop: None,
            declared: vec![("at".into(), "TIMESTAMPTZ".into())],
            rules: Vec::new(),
        })
        .unwrap();
        assert_eq!(parse_catalog(&record).unwrap().declared.len(), 1);
        let payload = 10;
        assert_eq!(record[payload + 8] & CATALOG_DECLARED, CATALOG_DECLARED);
        // The older reader's guard, verbatim: `b[8] & !(1 | CATALOG_DROPPING)`.
        assert_ne!(record[payload + 8] & !(1 | CATALOG_DROPPING), 0);
    }
}
