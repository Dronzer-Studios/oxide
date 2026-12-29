package dev.oxide.plugin.share;

import dev.oxide.plugin.generator.GeneratedChunk;
import dev.oxide.plugin.generator.GeneratorService;
import dev.oxide.plugin.watch.Activity;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.PosixFilePermissions;
import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.HexFormat;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.Semaphore;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.Supplier;

/**
 * Hands chunks to helper machines, so their CPU generates chunks for this server.
 *
 * <p>A helper runs the same jar and gives the same chunks. The server only sends work a helper has
 * room for, and only when it is busy itself; a chunk that is late, lost or fails is generated here
 * instead, so losing every helper costs a pause, never a chunk. Some chunks are generated here as
 * well and compared, and a helper that gets one wrong is not used again.
 *
 * <p>Off unless {@code share-port} is set. The key is in {@code share.key}, made on first use.
 */
public final class ShareServer {

    private static final int KEY_BYTES = 32;
    /** Chunks along the side of the squares handed out whole: neighbours share most of their work. */
    private static final int TILE_SHIFT = 3;
    private static final int MAX_TILES = 1 << 16;
    private static final int MAX_WINDOW = 1024;
    private static final int MAX_JOINING = 8;
    private static final int MAX_WATCHERS = 8;
    private static final int UPDATE_MILLIS = 500;
    private static final int MAX_CALL_BACKLOG = 1 << 16;
    private static final long LATE_NANOS = TimeUnit.SECONDS.toNanos(4);
    /**
     * How long work may stand in a helper's queues, in seconds. What stands there holds up the
     * chunks next to it here, so there is only enough that the helper never runs dry.
     */
    private static final double SHORT_WAIT = 0.02;
    private static final double LONG_WAIT = 0.06;
    /**
     * The same as shares of the way there and back. A far helper's work comes in clumps as long
     * as that way, and one that waited for less would stand idle between them.
     */
    private static final double SHORT_SHARE = 0.25;
    private static final double LONG_SHARE = 0.75;
    /** Every one of a helper's first chunks is checked, then one in this many. */
    private static final int CHECK_FIRST = 8;
    private static final int CHECK_ONE_IN = 200;

    private final GeneratorService service;
    private final System.Logger logger;
    private final byte[] key;
    private final String build = Protocol.build();
    private final int busy;
    private final List<Helper> helpers = new CopyOnWriteArrayList<>();
    /** Dimensions generated so far and their seeds, for a new helper to open before it is given work. */
    private final Map<String, Long> seen = new ConcurrentHashMap<>();
    private final Set<String> banned = ConcurrentHashMap.newKeySet();
    private final Map<Tile, Helper> tiles = new ConcurrentHashMap<>();
    private final Semaphore joining = new Semaphore(MAX_JOINING);
    private final ExecutorService workers;
    private final List<Link> watchers = new CopyOnWriteArrayList<>();
    private final Map<Link, String> waitingCalls = new ConcurrentHashMap<>();
    private volatile int running;
    private volatile byte[] datapack;
    private volatile String datapackHash;

    private record Tile(String dimension, long seed, int x, int z) {
    }

    private static final class Pending {
        final CompletableFuture<GeneratedChunk> future = new CompletableFuture<>();
        final Supplier<GeneratedChunk> local;
        final String dimension;
        final long since = System.nanoTime();

        final int x;
        final int z;

        Pending(String dimension, int x, int z, Supplier<GeneratedChunk> local) {
            this.dimension = dimension;
            this.x = x;
            this.z = z;
            this.local = local;
        }
    }

    /** Starts listening, or returns {@code null} when sharing is off or cannot start. */
    public static ShareServer start(GeneratorService service, System.Logger logger) {
        String port = service.setting("share-port", "0").trim();
        if (port.equals("0")) {
            return null;
        }
        try {
            ServerSocket socket = new ServerSocket();
            socket.setReuseAddress(true);
            socket.bind(new InetSocketAddress(service.setting("share-address", "0.0.0.0"), Integer.parseInt(port)));
            ShareServer server = new ShareServer(service, logger, readKey(service.dataDirectory().resolve("share.key")));
            daemon("oxide-share-accept").newThread(() -> server.accept(socket)).start();
            daemon("oxide-share-watch").newThread(server::watch).start();
            server.note(System.Logger.Level.INFO, "helpers can join on port " + port);
            return server;
        } catch (IOException | RuntimeException e) {
            logger.log(System.Logger.Level.ERROR, "could not listen for helpers on port " + port
                    + "; this server generates every chunk itself", e);
            return null;
        }
    }

    private ShareServer(GeneratorService service, System.Logger logger, byte[] key) {
        this.service = service;
        this.logger = logger;
        this.key = key;
        int cores = Runtime.getRuntime().availableProcessors();
        // Below this many chunks at once the server is keeping up, and faster than a network.
        this.busy = Math.max(1, cores / 4);
        this.workers = Executors.newFixedThreadPool(Math.max(2, cores / 2), daemon("oxide-share-worker"));
    }

    private static ThreadFactory daemon(String name) {
        AtomicInteger count = new AtomicInteger();
        return task -> {
            Thread thread = new Thread(task, name + "-" + count.incrementAndGet());
            thread.setDaemon(true);
            return thread;
        };
    }

    private void note(System.Logger.Level level, String text) {
        logger.log(level, text);
        Activity.event(level.getName(), text);
    }

    static byte[] readKey(Path file) throws IOException {
        if (!Files.exists(file)) {
            byte[] fresh = new byte[KEY_BYTES];
            new SecureRandom().nextBytes(fresh);
            Files.createDirectories(file.toAbsolutePath().getParent());
            try {
                Files.createFile(file, PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString("rw-------")));
            } catch (UnsupportedOperationException e) {
                Files.createFile(file);
            }
            Files.writeString(file, HexFormat.of().formatHex(fresh) + "\n");
        }
        return parseKey(Files.readString(file));
    }

    static byte[] parseKey(String text) {
        byte[] key = HexFormat.of().parseHex(text.trim());
        if (key.length != KEY_BYTES) {
            throw new IllegalArgumentException("a share key is " + KEY_BYTES * 2 + " hex digits");
        }
        return key;
    }

    /** Whether offering a chunk is worth its while; cheap, and asked for every chunk. */
    public boolean wants(String dimension, long seed) {
        seen.putIfAbsent(dimension, seed);
        return !helpers.isEmpty();
    }

    /**
     * Gives the chunk to a helper, or returns {@code null} when it should be generated here.
     *
     * @param running how many chunks are being generated here now
     * @param local   generates the chunk here, on whatever thread it is called
     */
    public CompletableFuture<GeneratedChunk> offer(String dimension, long seed, int x, int z, int running,
                                                   Supplier<GeneratedChunk> local) {
        this.running = running;
        Tile tile = new Tile(dimension, seed, x >> TILE_SHIFT, z >> TILE_SHIFT);
        Helper helper = tiles.get(tile);
        if (helper == null || !helper.open) {
            if (running < busy) {
                return null;
            }
            helper = null;
            // By how much each thread already has to do. By room in the window, a helper whose window
            // has grown would get everything, and one that has just joined nothing to grow with.
            double least = Double.MAX_VALUE;
            for (Helper h : helpers) {
                int waiting = h.pending.size();
                double load = (double) waiting / h.threads;
                if (h.open && waiting < h.window && load < least) {
                    least = load;
                    helper = h;
                }
            }
            if (helper == null) {
                return null;
            }
            if (tiles.size() > MAX_TILES) {
                tiles.clear();
            }
            tiles.put(tile, helper);
        } else if (helper.pending.size() >= helper.window + helper.threads) {
            return null;
        }
        Pending pending = new Pending(dimension, x, z, local);
        return helper.request(pending, seed, x, z) ? pending.future : null;
    }

    private void accept(ServerSocket socket) {
        while (true) {
            Socket peer;
            try {
                peer = socket.accept();
            } catch (IOException e) {
                logger.log(System.Logger.Level.WARNING, "accepting a helper failed", e);
                sleep(1000);
                continue;
            }
            if (!joining.tryAcquire()) {
                closeQuietly(peer);
                continue;
            }
            daemon("oxide-share-helper").newThread(() -> welcome(peer)).start();
        }
    }

    private void welcome(Socket peer) {
        Helper helper = null;
        boolean waiting = true;
        try {
            // Someone at the door gets seconds, and cannot stretch them by trickling bytes.
            CompletableFuture.delayedExecutor(10, TimeUnit.SECONDS).execute(new Doorkeeper(peer));
            Link link = new Link(peer, key, true, 6);
            Link.Message hello = link.receive();
            if (hello.type() == Protocol.WATCH) {
                Doorkeeper.LET_IN.add(peer);
                joining.release();
                waiting = false;
                show(link);
                return;
            }
            if (hello.type() != Protocol.HELLO) {
                throw new IOException("expected a hello");
            }
            String theirs = Protocol.getString(hello.body());
            String name = Protocol.getString(hello.body()).replaceAll("[^A-Za-z0-9._ -]", "?");
            name = name.substring(0, Math.min(40, name.length()));
            int threads = Math.clamp(hello.body().getInt(), 1, 512);
            Doorkeeper.LET_IN.add(peer);
            joining.release();
            waiting = false;
            String no = !theirs.equals(build) ? "it runs a different Oxide jar; copy this server's"
                    : banned.contains(machine(name)) ? "it returned a wrong chunk earlier" : null;
            if (no != null) {
                ByteArrayOutputStream out = new ByteArrayOutputStream();
                Protocol.putString(out, no);
                link.send(Protocol.REFUSED, out.toByteArray(), false);
                throw new IOException("helper " + name + " refused: " + no);
            }
            helper = new Helper(link, name, threads);
            helper.serve();
        } catch (IOException | RuntimeException e) {
            if (helper == null) {
                note(System.Logger.Level.WARNING, "a helper could not join from " + peer.getRemoteSocketAddress()
                        + ": " + e.getMessage());
            } else {
                helper.because(e.getMessage() == null ? "it hung up" : e.getMessage());
            }
        } finally {
            if (waiting) {
                joining.release();
            }
            Doorkeeper.LET_IN.remove(peer);
            if (helper != null) {
                helper.leave();
            }
            closeQuietly(peer);
        }
    }

    /** Sends what is going on to someone watching, until they stop. */
    private void show(Link link) throws IOException {
        if (watchers.size() >= MAX_WATCHERS) {
            return;
        }
        watchers.add(link);
        Activity.watched(true);
        try {
            long seenEvent = 0;
            while (true) {
                long last = Activity.lastEvent();
                String update = Activity.update(seenEvent, callsFor(link), running, describeHelpers());
                seenEvent = last;
                link.send(Protocol.WATCH, update.getBytes(StandardCharsets.UTF_8), false);
                sleep(UPDATE_MILLIS);
            }
        } finally {
            watchers.remove(link);
            waitingCalls.remove(link);
            Activity.watched(!watchers.isEmpty());
        }
    }

    /** What one watcher has not seen yet; taking the calls for one leaves them for the others. */
    private synchronized String callsFor(Link link) {
        String fresh = Activity.takeCalls();
        for (Link other : watchers) {
            waitingCalls.merge(other, fresh, (a, b) -> a.length() + b.length() > MAX_CALL_BACKLOG || a.equals("[]") ? b
                    : b.equals("[]") ? a : a.substring(0, a.length() - 1) + "," + b.substring(1));
        }
        String calls = waitingCalls.remove(link);
        return calls == null ? "[]" : calls;
    }

    private String describeHelpers() {
        List<String> all = new ArrayList<>();
        for (Helper h : helpers) {
            all.add("{\"name\":" + Activity.quote(h.name) + ",\"threads\":" + h.threads + ",\"window\":" + h.window
                    + ",\"pending\":" + h.pending.size() + ",\"chunks\":" + h.total() + ",\"bytes\":" + h.link.bytesReceived()
                    + ",\"seconds\":" + (System.nanoTime() - h.joined) / 1_000_000_000L + "}");
        }
        return "[" + String.join(",", all) + "]";
    }

    /** Hangs up on a peer that has not shown it holds the key in time. */
    private record Doorkeeper(Socket peer) implements Runnable {
        static final Set<Socket> LET_IN = ConcurrentHashMap.newKeySet();

        @Override
        public void run() {
            if (!LET_IN.contains(peer)) {
                closeQuietly(peer);
            }
        }
    }

    /** A helper's connections are called name.1, name.2 and so on. */
    private static String machine(String name) {
        return name.replaceFirst("\\.\\d+$", "");
    }

    private synchronized String datapackHash() throws IOException {
        if (datapackHash == null) {
            datapackHash = Protocol.hash(service.resolveDatapackPath());
        }
        return datapackHash;
    }

    private synchronized byte[] datapack() {
        if (datapack == null) {
            datapack = Protocol.zip(service.resolveDatapackPath());
        }
        return datapack;
    }

    /** Looks for late chunks, and steers how much each helper is given. */
    private void watch() {
        int round = 0;
        while (true) {
            sleep(250);
            round++;
            for (Helper helper : helpers) {
                try {
                    helper.expire();
                    if (round % 4 == 0) {
                        helper.steer();
                    }
                    if (round % 20 == 0) {
                        helper.post(Protocol.PING, new byte[0]);
                    }
                    if (round % 240 == 0) {
                        helper.report();
                    }
                } catch (RuntimeException e) {
                    logger.log(System.Logger.Level.WARNING, "looking after helper " + helper.name + " failed", e);
                }
            }
        }
    }

    /** Generates here what a helper did not. */
    private void generateHere(Pending pending) {
        workers.execute(() -> {
            try {
                pending.future.complete(pending.local.get());
            } catch (Throwable t) {
                pending.future.completeExceptionally(t);
            }
        });
    }

    private static void sleep(long millis) {
        try {
            Thread.sleep(millis);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    private static void closeQuietly(Socket socket) {
        try {
            socket.close();
        } catch (IOException ignored) {
            // Nothing more to do with it.
        }
    }

    private final class Helper {
        final Link link;
        final String name;
        final int threads;
        final Map<Integer, Pending> pending = new ConcurrentHashMap<>();
        final BlockingQueue<Link.Message> outbox = new LinkedBlockingQueue<>();
        final AtomicInteger ids = new AtomicInteger();
        final Map<String, Integer> dimensions = new ConcurrentHashMap<>();
        final Map<Integer, String[]> blockNames = new ConcurrentHashMap<>();
        final Map<Integer, String[]> biomeNames = new ConcurrentHashMap<>();
        final long joined = System.nanoTime();
        volatile boolean open;
        private boolean prepared;
        private int failures;
        /** Chunks it may have at once. */
        volatile int window;
        private final Terrain terrain = new Terrain();
        /** Why it left; the first reason counts, the rest follow from it. */
        private String reason;
        /** Since the last {@link #steer}, guarded by this: chunks, their time in the helper's queues, the least any took without that, late ones. */
        private int done;
        private double seconds;
        private double way = Double.MAX_VALUE;
        private int late;
        private long total;
        private long reported;
        private long reportedBytes;

        Helper(Link link, String name, int threads) {
            this.link = link;
            this.name = name;
            this.threads = threads;
            this.window = threads * 2;
        }

        /** Runs the connection until it ends, on the thread that accepted it. */
        void serve() throws IOException {
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            out.write(service.nativeDecoration() ? 1 : 0);
            out.write(service.fastTerrain() ? 1 : 0);
            Protocol.putString(out, datapackHash());
            daemon("oxide-share-send").newThread(this::write).start();
            post(Protocol.WELCOME, out.toByteArray());
            while (true) {
                Link.Message message = link.receive();
                ByteBuffer body = message.body();
                switch (message.type()) {
                    case Protocol.DATAPACK -> post(Protocol.DATAPACK, datapack());
                    case Protocol.READY -> {
                        if (!prepared) {
                            prepared = true;
                            seen.forEach(this::dimension);
                            post(Protocol.READY, new byte[0]);
                            continue;
                        }
                        link.working();
                        open = true;
                        helpers.add(this);
                        note(System.Logger.Level.INFO, "helper " + name + " joined with " + threads + " threads");
                    }
                    case Protocol.NAMES -> {
                        int dimension = body.getInt();
                        Map<Integer, String[]> names = body.get() == 1 ? biomeNames : blockNames;
                        String[] known = names.getOrDefault(dimension, new String[0]);
                        int first = body.getInt();
                        int count = body.getInt();
                        if (first != known.length || count < 0 || count > body.remaining()) {
                            throw new IOException("palette names out of order");
                        }
                        String[] all = java.util.Arrays.copyOf(known, first + count);
                        for (int i = first; i < all.length; i++) {
                            all[i] = Protocol.getString(body);
                        }
                        names.put(dimension, all);
                    }
                    case Protocol.CHUNK -> receive(body);
                    case Protocol.FAILED -> {
                        Pending failed = pending.remove(body.getInt());
                        if (failures++ % 1000 == 0) {
                            note(System.Logger.Level.WARNING, "helper " + name + " could not generate a chunk: "
                                    + Protocol.getString(body) + "; it is generated here (failure " + failures + ")");
                        }
                        if (failed != null) {
                            generateHere(failed);
                        }
                    }
                    case Protocol.PING -> { }
                    default -> throw new IOException("unknown message " + message.type());
                }
            }
        }

        private void receive(ByteBuffer body) {
            int id = body.getInt();
            Protocol.Unpacked unpacked;
            try {
                unpacked = Protocol.unpack(terrain, body); // Even a late one: the next one builds on it.
            } catch (RuntimeException e) {
                because("it sent a broken chunk: " + e);
                link.close(); // Which has all that is pending generated here.
                return;
            }
            Pending chunk = pending.remove(id);
            if (chunk == null) {
                return; // Late, and already generated here.
            }
            int waited = unpacked.waited();
            int dimension = dimensions.getOrDefault(chunk.dimension, -1);
            String[] blocks = blockNames.getOrDefault(dimension, new String[0]);
            String[] biomes = biomeNames.getOrDefault(dimension, new String[0]);
            long n;
            synchronized (this) {
                done++;
                seconds += waited / 1e6;
                way = Math.min(way, (System.nanoTime() - chunk.since) / 1e9 - waited / 1e6);
                n = total++;
            }
            Activity.call(Activity.Call.HELPER, chunk.since, chunk.dimension, chunk.x, chunk.z);
            boolean check = n < CHECK_FIRST || n % CHECK_ONE_IN == 0;
            workers.execute(() -> {
                if (banned.contains(machine(name))) {
                    generateHere(chunk);
                    return;
                }
                try {
                    GeneratedChunk made = Protocol.decode(unpacked, blocks, biomes);
                    if (check) {
                        long began = System.nanoTime();
                        GeneratedChunk own = chunk.local.get();
                        Activity.call(Activity.Call.CHECK, began, chunk.dimension, chunk.x, chunk.z);
                        if (!own.sameAs(made)) {
                            banned.add(machine(name));
                            because("it returned a wrong chunk");
                            link.close();
                        }
                        made = own;
                    }
                    chunk.future.complete(made);
                } catch (Throwable t) {
                    because("it sent a broken chunk: " + t);
                    link.close();
                    generateHere(chunk);
                }
            });
        }

        synchronized long total() {
            return total;
        }

        synchronized void because(String why) {
            if (reason == null) {
                reason = why;
            }
        }

        boolean request(Pending chunk, long seed, int x, int z) {
            int dimension = dimension(chunk.dimension, seed);
            int id = ids.incrementAndGet();
            pending.put(id, chunk);
            post(Protocol.REQUEST, ByteBuffer.allocate(16).putInt(id).putInt(dimension).putInt(x).putInt(z).array());
            // It may have left between being chosen and the chunk being noted down.
            return open || pending.remove(id) == null;
        }

        private int dimension(String name, long seed) {
            Integer known = dimensions.get(name);
            if (known != null) {
                return known;
            }
            synchronized (dimensions) {
                return dimensions.computeIfAbsent(name, n -> {
                    int index = dimensions.size();
                    ByteArrayOutputStream out = new ByteArrayOutputStream();
                    Protocol.putInt(out, index);
                    Protocol.putLong(out, seed);
                    Protocol.putString(out, n);
                    post(Protocol.DIMENSION, out.toByteArray());
                    return index;
                });
            }
        }

        void post(int type, byte[] body) {
            outbox.add(new Link.Message((byte) type, ByteBuffer.wrap(body)));
        }

        private void write() {
            try {
                while (true) {
                    Link.Message message = outbox.take();
                    if (message.type() == 0) {
                        return;
                    }
                    link.send(message.type(), message.body().array(), !outbox.isEmpty());
                }
            } catch (IOException e) {
                link.close();
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }

        void expire() {
            long now = System.nanoTime();
            for (Map.Entry<Integer, Pending> entry : pending.entrySet()) {
                if (now - entry.getValue().since > LATE_NANOS && pending.remove(entry.getKey(), entry.getValue())) {
                    synchronized (this) {
                        if (late++ == 0) {
                            Activity.event("WARNING", "helper " + name + " is late with chunk " + entry.getValue().x + ", "
                                    + entry.getValue().z + "; it is generated here, and the helper gets less at once");
                        }
                    }
                    generateHere(entry.getValue());
                }
            }
        }

        synchronized void steer() {
            double wait = done == 0 ? 0 : seconds / done;
            double far = done == 0 ? 0 : Math.max(0, way);
            if (late > 0) {
                window = Math.max(threads, window / 2);
            } else if (wait > Math.max(LONG_WAIT, LONG_SHARE * far)) {
                window = Math.max(threads, window * 4 / 5);
            } else if (done > 0 && wait < Math.max(SHORT_WAIT, SHORT_SHARE * far) && pending.size() > window / 2) {
                window = Math.min(MAX_WINDOW, window + Math.max(2, window / 4));
            }
            done = 0;
            seconds = 0;
            way = Double.MAX_VALUE;
            late = 0;
        }

        void report() {
            long chunks;
            long bytes = link.bytesReceived();
            synchronized (this) {
                chunks = total - reported;
                reported = total;
            }
            if (chunks > 0) {
                logger.log(System.Logger.Level.INFO, String.format("helper %s: %.0f chunks/s over the last minute, "
                        + "%.1f KB each, up to %d at once", name, chunks / 60.0, (bytes - reportedBytes) / 1e3 / chunks, window));
            }
            reportedBytes = bytes;
        }

        void leave() {
            open = false;
            helpers.remove(this);
            tiles.values().removeIf(h -> h == this);
            outbox.add(new Link.Message((byte) 0, ByteBuffer.allocate(0)));
            link.close();
            List<Pending> left = new ArrayList<>();
            for (Integer id : pending.keySet()) {
                Pending chunk = pending.remove(id);
                if (chunk != null) {
                    left.add(chunk);
                }
            }
            left.forEach(ShareServer.this::generateHere);
            note(System.Logger.Level.INFO, String.format("helper %s is gone after %d chunks in %d s: %s; "
                    + "%d chunks moved here", name, total, (System.nanoTime() - joined) / 1_000_000_000L, reason, left.size()));
        }
    }
}
