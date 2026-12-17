package io.github.kokorodonguri.riscord

/** A bounded, ordered window. Evict pages at the opposite end to the requested page. */
internal data class HistoryWindow<T>(val items: List<T>, val hasOlder: Boolean, val hasNewer: Boolean)

internal fun <T> mergeHistoryWindow(
    current: List<T>, fetched: List<T>, older: Boolean, newer: Boolean,
    hasOlder: Boolean, hasNewer: Boolean, arrivedDuringFetch: Boolean,
    limit: Int, pageSize: Int, id: (T) -> String,
): HistoryWindow<T> {
    fun key(item: T) = id(item).padStart(20, '0')
    val min = fetched.minOfOrNull(::key)
    val max = fetched.maxOfOrNull(::key)
    val retained = when {
        older || newer -> current
        hasNewer -> emptyList()
        min == null || max == null -> emptyList()
        else -> {
            // 古い分を残すのは、取得したページと手元の分が重なっていてつながっていると分かるときだけ。
            // 重なりがなければ間に取りこぼしがあり、ページが満杯でなければ手元の古い分はもう消えている
            val contiguous = fetched.size == pageSize && current.any { key(it) in min..max }
            current.filter { key(it) > max || (contiguous && key(it) < min) }
        }
    }
    val merged = (fetched + retained).distinctBy(id).sortedBy(::key)
    return HistoryWindow(
        if (older) merged.take(limit) else merged.takeLast(limit),
        if (newer) hasOlder || merged.size > limit else fetched.size == pageSize,
        when {
            older -> hasNewer || merged.size > limit
            newer -> fetched.size == pageSize || arrivedDuringFetch
            else -> hasNewer && arrivedDuringFetch
        },
    )
}
