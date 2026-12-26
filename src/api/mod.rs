pub mod backup;
pub mod composite;
pub mod evaluate;
pub mod field;
pub mod filter;
pub mod guard;
pub mod include;
pub mod index;
mod kept;
mod listing;
pub mod migration;
pub mod plan;
pub mod query;
pub mod references;
pub mod relationship;
pub mod search_raw;
pub mod simulation;
pub mod sort;
pub mod storage;
mod unreadable;

pub use backup::{iterate_entities, iterate_snapshot, restore_entities, restore_raw_entities};
pub use field::{
    NotAnObject, filter_fields, get_nested_value, parse_fields_param, set_nested_field,
};
pub use filter::{
    filters_match_entity, search_matches_entity, search_pattern, stored_filters_match_entity,
};
pub use guard::{ERR_ABANDONED, ERR_BUSY, ERR_DEADLINE, Guard, GuardError};
pub use include::{
    EntityReader, ReadEntityById, apply_includes, extract_auto_includes, merge_includes,
    read_entity_by_id_func, set_read_entity_by_id_func,
};
pub use index::{
    cache_dependencies, ensure_sort_index, entity_version, get_list_for_indexed_fields,
    get_sorted_entity_ids_by_field, index_backlog, index_exists_for_field,
};
pub use kept::KeptCopies;
pub use listing::{ListedIds, import_listing_rejections};
pub use migration::{
    ACTION_SET, MigrationError, MigrationQuery, execute_migrations, execute_migrations_as,
    execute_migrations_count, parse_migration_query,
};
pub use plan::{
    LaneSlot, ListQuery, ListResult, SeqFilter, acquire_hook_lane, deadline_from_config, eq_key,
    heavy_lane_size, heavy_waiting, lane_slots, plan, queue_timeout, read_includes, snapshot,
    stored_candidates,
};
pub use query::{
    apply_query_filter, apply_stored_query_filter, execute_query, execute_query_guarded,
    plan_query, plan_query_guarded, query_filter_is_empty, query_filter_matches_entity,
    stream_query_guarded,
};
pub use references::{batch_end, import_reference_rejections, reference_limit};
pub use relationship::{extract_sub_entities, merge_with_existing, relink_copies};
pub use search_raw::{lowered_search_pattern, search_matches_bytes};
pub use simulation::{
    EntityLoader, SchemaLoader, WriteSimulation, nested_entity_types, nested_entity_types_of_map,
};
pub use sort::sort_entities;
pub use storage::{
    BatchError, BatchOperation, ByteFields, CORE_ENTITY_TYPE_PREFIX, ERR_BATCH_UPDATE,
    ERR_BATCH_VALIDATION, ImportData, ImportItem, ImportRejection, NULL_DOCUMENT_PANIC,
    SCHEMA_TOO_DEEP_MESSAGE, StoredDocument, WriteFailure, add_entity_type, apply_filters_to_list,
    check_new_entity_type, commit_batch, count_all_entities, count_entities,
    count_entities_per_type, create_entity_type, delete_all, delete_all_entities,
    delete_entity_by_id, delete_entity_documents, delete_entity_type, dump_all, encode_document,
    entity_exists, entity_ids, entity_type_exists, get_entity_schema, get_list_of_ids, import_all,
    is_core_entity_type, list_entities, list_entities_guarded, list_entity_types,
    list_public_entity_types, new_import_rejection, note_write_failure, paginate,
    read_document_pages, read_entity_by_id, read_entity_bytes_by_id, read_stored_document,
    schema_too_deep, take_write_failure, try_create_entity_type_with_schema,
    try_delete_all_entities, try_import_all, try_import_listed, try_update_entity_schema,
    update_entity_by_id, update_entity_by_id_as, update_entity_schema, update_list_of_entities,
    update_list_of_entities_as, validate_import, write_entity, write_entity_bytes,
    write_entity_bytes_as, write_list_of_entities, write_list_of_entities_bytes,
    write_list_of_entities_bytes_as,
};
pub use unreadable::{
    Report, UnreadableReports, forget_unreadable_reports, read_document, report_unreadable,
};
pub(crate) use unreadable::{decode_bytes, decode_stored, find_document, stored_bytes};
