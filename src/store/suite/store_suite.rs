/// Adds the shared store tests to a test module, in one module for each topic.
///
/// # Note
/// - The expression makes a new, empty store. It runs once for each test.
/// - A test is a function in the topic's file that is listed here.
macro_rules! store_suite {
    (@topic $new:expr; $topic:ident; $($test:ident),* $(,)?) => {
        mod $topic {
            use super::*;

            $(
                #[test]
                fn $test() {
                    $crate::store::suite::$topic::$test(&$new);
                }
            )*
        }
    };
    ($new:expr) => {
        $crate::store::suite::store_suite!(
            @topic $new; keys;
            get_missing,
            set_then_get,
            set_replaces,
            set_empty_value,
            delete,
            delete_missing,
            keys_are_separate,
            empty_key,
            zero_bytes,
            every_byte,
            large_value,
            large_keys,
        );
        $crate::store::suite::store_suite!(
            @topic $new; buffers;
            get_into_replaces,
            get_into_reuses_allocation,
            get_many_into_replaces,
            get_many_into_reuses_allocations,
            scan_into_replaces,
            scan_into_reuses_allocations,
            scan_keys_into_replaces,
            scan_keys_into_reuses_allocations,
            in_transaction,
            on_snapshot,
        );
        $crate::store::suite::store_suite!(
            @topic $new; get_many;
            in_order_of_keys,
            missing_keys,
            no_keys,
            repeated_keys,
            own_writes,
            own_delete_range,
            changed_read_conflicts,
            missing_read_conflicts,
            ignores_other_keys,
            is_consistent_with_earlier_reads,
            snapshot_keeps_values,
        );
        $crate::store::suite::store_suite!(
            @topic $new; exists;
            missing,
            after_set,
            empty_value,
            after_delete,
            own_writes,
            own_delete_range,
            set_conflicts,
            delete_conflicts,
            ignores_other_keys,
            snapshot_keeps_keys,
        );
        $crate::store::suite::store_suite!(
            @topic $new; transactions;
            isolation,
            get_own_set,
            get_own_delete,
            writes_are_hidden_until_commit,
            drop_discards_writes,
            changed_read_conflicts,
            missing_read_conflicts,
            deleted_read_conflicts,
            reads_are_consistent,
            get_after_unrelated_commit,
            blind_writes_commit,
            write_skew_conflicts,
            read_only_commit_after_change,
            deferred_commit,
            deferred_commit_conflicts,
            empty_commit_after_deferred,
            snapshot_reads_pin_start_version,
            snapshot_disjoint_writes_commit,
            snapshot_write_write_conflicts,
            snapshot_read_only_commit_never_conflicts,
            snapshot_savepoint_rollback_avoids_write_conflict,
            snapshot_stamped_write_conflict,
        );
        $crate::store::suite::store_suite!(
            @topic $new; sequences;
            commits_increase,
            deferred_commits_increase,
            store_writes_increase,
            read_only_commit,
            snapshot_has_last_commit,
            snapshot_before_commit,
            of_store,
            of_store_ignores_open_transactions,
            of_transaction,
            of_transaction_before_its_commit,
        );
        $crate::store::suite::store_suite!(
            @topic $new; scans;
            in_order,
            bounds,
            limit,
            empty_range,
            own_writes,
            own_deletes_skip_limit,
            insert_conflicts,
            change_conflicts,
            ignores_keys_outside_range,
            ignores_keys_past_limit,
            insert_before_limit_conflicts,
            get_after_scan_is_consistent,
            reverse_in_order,
            reverse_bounds,
            reverse_limit,
            reverse_own_writes,
            reverse_own_deletes_skip_limit,
            reverse_ignores_keys_outside_range,
            reverse_ignores_keys_past_limit,
            reverse_insert_before_limit_conflicts,
            byte_order,
            prefix_order,
            empty_key,
            large_keys,
        );
        $crate::store::suite::store_suite!(
            @topic $new; scan_keys;
            in_order,
            reverse,
            bounds,
            limit,
            empty_range,
            own_writes,
            insert_conflicts,
            delete_conflicts,
            ignores_keys_outside_range,
            ignores_keys_past_limit,
            snapshot_keeps_keys,
        );
        $crate::store::suite::store_suite!(
            @topic $new; count_ranges;
            in_range,
            bounds,
            empty_range,
            without_keys,
            own_writes,
            insert_conflicts,
            delete_conflicts,
            ignores_keys_outside_range,
            snapshot_keeps_count,
        );
        $crate::store::suite::store_suite!(
            @topic $new; delete_ranges;
            in_range,
            bounds,
            empty_range,
            without_keys,
            own_delete_hides_keys,
            hidden_until_commit,
            drop_discards,
            set_after_is_kept,
            set_before_is_deleted,
            deletes_keys_committed_before_it,
            conflicts_with_get,
            conflicts_with_scan,
            ignores_reads_outside_range,
            snapshot_keeps_keys,
        );
        $crate::store::suite::store_suite!(
            @topic $new; snapshots;
            of_empty_store,
            keeps_old_values,
            hides_open_transactions,
            are_separate,
            scan_bounds_and_limit,
            scan_reverse,
            copies_in_pages,
        );
        $crate::store::suite::store_suite!(
            @topic $new; stamped_keys;
            key_holds_sequence,
            empty_prefix_and_suffix,
            keys_are_in_commit_order,
            one_commit_shares_a_number,
            hidden_from_own_reads,
            drop_discards,
            delete_range_after_deletes_it,
            delete_range_before_keeps_it,
            conflicts_with_scan,
            on_the_store,
            set_and_delete_after_overwrite_it,
        );
        $crate::store::suite::store_suite!(
            @topic $new; savepoints;
            rollback_discards_later_writes,
            rollback_without_later_writes,
            writes_after_rollback,
            rollback_again,
            nested,
            rollback_removes_later_savepoints,
            savepoint_of_another_transaction,
            range_delete_rolls_back,
            stamped_set_rolls_back,
            reads_still_conflict,
        );
        $crate::store::suite::store_suite!(
            @topic $new; syncs;
            empty_store,
            keeps_commits,
            ignores_open_transactions,
        );
        $crate::store::suite::store_suite!(
            @topic $new; prefixes_and_batches;
            prefix_operations,
            batch_writes_are_atomic,
            scan_cursor_paginates,
        );
        $crate::store::suite::store_suite!(
            @topic $new; randomized;
            store_operations,
            transactions,
            snapshots,
        );
        $crate::store::suite::store_suite!(
            @topic $new; concurrent;
            increments_are_not_lost,
            transfers_keep_total,
            snapshot_sequences_increase,
            no_write_skew,
            stamped_sets_do_not_conflict,
        );
        $crate::store::suite::store_suite!(
            @topic $new; serializability;
            random_history,
        );
    };
}

pub(crate) use store_suite;
