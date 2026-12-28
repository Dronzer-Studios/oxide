package dev.oxide.plugin.watch;

import java.lang.management.ManagementFactory;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Deque;
import java.util.List;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.LongAdder;

/**
 * What Oxide is being asked to do and what it does about it, for the live console.
 *
 * <p>Every call is counted and timed. The calls themselves are only kept while someone watches,
 * and then a limited number per update: at hundreds of chunks a second nobody reads them all, and
 * the console says how many it left out.
 */
public final class Activity {

    /** The things the server calls into Oxide for, and what Oxide does with them. */
    public enum Call {
        /** Terrain and decoration computed on this machine. */
        GENERATE,
        /** A chunk that came back from a helper, from request to arrival. */
        HELPER,
        /** A helper's chunk computed here as well, to compare. */
        CHECK,
        /** A finished chunk written into the server's chunk. */
        APPLY,
        LIGHT_SKY,
        LIGHT_BLOCK,
        /** Light the server had to do itself. */
        LIGHT_DECLINED,
        /** A terrain height, asked for to place a structure. */
        HEIGHT,
        /** A chunk left to vanilla. */
        FALLBACK
    }

    private static final int KEPT_EVENTS = 200;
    private static final int CALLS_PER_KIND = 12;
    private static final int PLACES = 900;

    private static final Call[] CALLS = Call.values();
    private static final LongAdder[] COUNTS = adders();
    private static final LongAdder[] NANOS = adders();
    /** Where chunks were made, kept as well as the few calls: {@code [x, z, world * 2 + by a helper]}. */
    private static final AtomicInteger PLACED = new AtomicInteger();
    private static final AtomicInteger[] KEPT = new AtomicInteger[CALLS.length];
    private static final ConcurrentLinkedQueue<String> RECENT = new ConcurrentLinkedQueue<>();
    private static final Deque<Event> EVENTS = new ArrayDeque<>();
    private static final long STARTED = System.currentTimeMillis();
    private static long lastEvent;
    private static volatile boolean watched;

    static {
        for (int i = 0; i < KEPT.length; i++) {
            KEPT[i] = new AtomicInteger();
        }
    }

    private record Event(long number, String json) {
    }

    private Activity() {
    }

    private static LongAdder[] adders() {
        LongAdder[] adders = new LongAdder[Call.values().length];
        for (int i = 0; i < adders.length; i++) {
            adders[i] = new LongAdder();
        }
        return adders;
    }

    /** One call that began at {@code began} (a {@link System#nanoTime}) and is now over. */
    public static void call(Call call, long began, String dimension, int x, int z) {
        long nanos = System.nanoTime() - began;
        COUNTS[call.ordinal()].increment();
        NANOS[call.ordinal()].add(nanos);
        if (watched && (call == Call.GENERATE || call == Call.HELPER) && PLACED.getAndIncrement() < PLACES) {
            int world = dimension.endsWith("overworld") ? 0 : dimension.endsWith("the_nether") ? 1 : 2;
            RECENT.add("[" + x + "," + z + "," + (world * 2 + (call == Call.HELPER ? 1 : 0)) + "]");
        }
        if (watched && KEPT[call.ordinal()].getAndIncrement() < CALLS_PER_KIND) {
            RECENT.add("[" + System.currentTimeMillis() + "," + call.ordinal() + "," + nanos / 1000 + ","
                    + quote(dimension) + "," + x + "," + z + "," + quote(Thread.currentThread().getName()) + "]");
        }
    }

    /** Something worth a line in the log: a dimension opened, a helper joined, a failure. */
    public static void event(String level, String text) {
        synchronized (EVENTS) {
            lastEvent++;
            EVENTS.addLast(new Event(lastEvent, "[" + System.currentTimeMillis() + "," + quote(level) + "," + quote(text) + "]"));
            if (EVENTS.size() > KEPT_EVENTS) {
                EVENTS.removeFirst();
            }
        }
    }

    public static void watched(boolean now) {
        watched = now;
        if (!now) {
            RECENT.clear();
        }
    }

    /** The calls since the last time, as a JSON array. Everyone watching gets the same ones. */
    public static String takeCalls() {
        List<String> calls = new ArrayList<>();
        for (String call = RECENT.poll(); call != null; call = RECENT.poll()) {
            calls.add(call);
        }
        PLACED.set(0);
        for (AtomicInteger kept : KEPT) {
            kept.set(0);
        }
        return "[" + String.join(",", calls) + "]";
    }

    public static long lastEvent() {
        synchronized (EVENTS) {
            return lastEvent;
        }
    }

    /** One update as a JSON object: totals, which the reader turns into rates, and what is new. */
    public static String update(long afterEvent, String calls, int running, String helpers) {
        StringBuilder out = new StringBuilder("{\"now\":").append(System.currentTimeMillis())
                .append(",\"started\":").append(STARTED).append(",\"totals\":{");
        for (Call call : CALLS) {
            out.append(call.ordinal() == 0 ? "" : ",").append(quote(call.name())).append(":[")
                    .append(COUNTS[call.ordinal()].sum()).append(',').append(NANOS[call.ordinal()].sum() / 1000).append(']');
        }
        Runtime runtime = Runtime.getRuntime();
        double cpu = ManagementFactory.getOperatingSystemMXBean() instanceof com.sun.management.OperatingSystemMXBean os
                ? os.getProcessCpuLoad() : -1;
        out.append("},\"running\":").append(running)
                .append(",\"cores\":").append(runtime.availableProcessors())
                .append(",\"cpu\":").append(Double.isFinite(cpu) ? Math.round(cpu * 1000) / 1000.0 : -1)
                .append(",\"heap\":[").append(runtime.totalMemory() - runtime.freeMemory()).append(',').append(runtime.maxMemory())
                .append("],\"helpers\":").append(helpers).append(",\"calls\":").append(calls).append(",\"events\":[");
        String between = "";
        synchronized (EVENTS) {
            for (Event event : EVENTS) {
                if (event.number > afterEvent) {
                    out.append(between).append(event.json);
                    between = ",";
                }
            }
        }
        return out.append("]}").toString();
    }

    public static String quote(String text) {
        StringBuilder out = new StringBuilder(text.length() + 2).append('"');
        for (int i = 0; i < text.length(); i++) {
            char c = text.charAt(i);
            if (c == '"' || c == '\\') {
                out.append('\\').append(c);
            } else if (c < ' ') {
                out.append(String.format("\\u%04x", (int) c));
            } else {
                out.append(c);
            }
        }
        return out.append('"').toString();
    }
}
