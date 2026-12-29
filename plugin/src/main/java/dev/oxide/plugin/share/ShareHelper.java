package dev.oxide.plugin.share;

import dev.oxide.plugin.ffi.OxideNative;
import dev.oxide.plugin.generator.GeneratedChunk;
import dev.oxide.plugin.generator.GeneratorHost;
import dev.oxide.plugin.generator.GeneratorService;
import dev.oxide.plugin.generator.PaletteNames;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.time.LocalTime;
import java.time.temporal.ChronoUnit;
import java.util.Map;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;

/**
 * Lends this machine's CPU to a server: {@code java -jar Oxide.jar <host:port> [--threads N]
 * [--links N] [--name NAME] [--key-file FILE]}. The key is the server's {@code vertex/oxide/share.key}, in the
 * file named or in {@code OXIDE_SHARE_KEY}. Everything else comes from the server. Stop it any
 * time; the server carries on without it.
 *
 * <p>It keeps several connections open and generates for all of them with the same threads: over a
 * long way one connection is held back by its own round trips and by every lost packet, and several
 * are not held back together.
 *
 * <p>With {@code --watch} it generates nothing, and instead prints what Oxide is doing on that
 * server: one JSON object per line, twice a second.
 */
public final class ShareHelper {

    private static final int DEFAULT_LINKS = 12;

    private final InetSocketAddress server;
    private final byte[] key;
    private final int threads;
    private final Shared shared;
    private final String name;
    private final Path cache;
    private final String build = Protocol.build();

    /** What the connections of one helper have in common. */
    private static final class Shared {
        final ExecutorService pool;
        private String settings;
        private GeneratorService service;

        Shared(int threads) {
            this.pool = Executors.newFixedThreadPool(threads, task -> {
                Thread thread = new Thread(task, "oxide-share-generate");
                thread.setDaemon(true);
                thread.setPriority(Thread.MIN_PRIORITY);
                return thread;
            });
        }

        /** One generator for all, unless the server changed its settings; then the old one is left be. */
        synchronized GeneratorService service(ShareHelper helper, Path datapack, boolean decorated, boolean fast) throws IOException {
            String wanted = datapack.getFileName() + " " + decorated + " " + fast;
            if (!wanted.equals(settings)) {
                service = new GeneratorService(helper.new Host(datapack, decorated, fast));
                settings = wanted;
            }
            return service;
        }
    }

    private ShareHelper(InetSocketAddress server, byte[] key, int threads, Shared shared, String name, Path cache) {
        this.server = server;
        this.key = key;
        this.threads = threads;
        this.shared = shared;
        this.name = name;
        this.cache = cache;
    }

    public static void main(String[] args) throws Exception {
        String address = null;
        int threads = Runtime.getRuntime().availableProcessors();
        String name = java.net.InetAddress.getLocalHost().getHostName();
        String key = System.getenv("OXIDE_SHARE_KEY");
        int links = 0;
        boolean watch = false;
        for (int i = 0; i < args.length; i++) {
            switch (args[i]) {
                case "--threads" -> threads = Math.max(1, Integer.parseInt(args[++i]));
                case "--links" -> links = Math.clamp(Integer.parseInt(args[++i]), 1, 16);
                case "--watch" -> watch = true;
                case "--name" -> name = args[++i];
                case "--key-file" -> key = Files.readString(Path.of(args[++i]));
                default -> address = args[i];
            }
        }
        int colon = address == null ? -1 : address.lastIndexOf(':');
        if (colon < 1 || key == null) {
            System.err.println("usage: java -jar Oxide.jar <host:port> [--threads N] [--links N] [--name NAME] [--key-file FILE] [--watch]\n"
                    + "The key is the server's vertex/oxide/share.key; without --key-file it is read from OXIDE_SHARE_KEY.");
            System.exit(2);
        }
        String host = address.substring(0, colon);
        int port = Integer.parseInt(address.substring(colon + 1));
        Path cache = Path.of(System.getProperty("user.home"), ".cache", "oxide-share");
        byte[] secret = ShareServer.parseKey(key);
        if (watch) {
            watch(new InetSocketAddress(host, port), secret);
            return;
        }
        links = Math.min(threads, links == 0 ? DEFAULT_LINKS : links);
        Shared shared = new Shared(threads);
        for (int i = 0; i < links; i++) {
            // The threads are shared, but the server counts on so many from each connection.
            int share = threads / links + (i < threads % links ? 1 : 0);
            ShareHelper helper = new ShareHelper(new InetSocketAddress(host, port), secret, share, shared,
                    links == 1 ? name : name + "." + (i + 1), cache);
            Thread thread = new Thread(helper::stay, "oxide-share-" + (i + 1));
            thread.start();
        }
    }

    /** Keeps this connection up for good. */
    private void stay() {
        int wait = 1;
        while (true) {
            long begun = System.nanoTime();
            try {
                run();
            } catch (java.io.EOFException e) {
                log("not connected: the server hung up; if this repeats, check that the key is the server's");
            } catch (IOException | RuntimeException e) {
                log("not connected: " + e.getMessage());
            }
            wait = System.nanoTime() - begun > TimeUnit.MINUTES.toNanos(1) ? 1 : Math.min(30, wait * 2);
            try {
                Thread.sleep(wait * 1000L);
            } catch (InterruptedException e) {
                return;
            }
        }
    }

    /** Ends, with an error, when the connection does. */
    private static void watch(InetSocketAddress server, byte[] key) throws IOException {
        try (Socket socket = new Socket()) {
            socket.connect(server, 10_000);
            Link link = new Link(socket, key, false, 6);
            link.working();
            link.send(Protocol.WATCH, new byte[0], false);
            while (true) {
                Link.Message message = link.receive();
                if (message.type() == Protocol.WATCH) {
                    byte[] json = new byte[message.body().remaining()];
                    message.body().get(json);
                    System.out.println(new String(json, java.nio.charset.StandardCharsets.UTF_8));
                }
            }
        }
    }

    private static void log(String message) {
        System.out.println(LocalTime.now().truncatedTo(ChronoUnit.SECONDS) + " " + message);
    }

    private record Dimension(int index, String name, long seed) {
    }

    /** A chunk has no body yet: what packs it learns from the ones before. {@code waited}: how long the request stood before a thread took it up. */
    private record Outgoing(int type, int id, byte[] body, int dimension, GeneratedChunk chunk, long waited, long ready) {
        Outgoing(int type, byte[] body, int dimension, GeneratedChunk chunk) {
            this(type, 0, body, dimension, chunk, 0, System.nanoTime());
        }
    }

    private static final Outgoing STOP = new Outgoing(0, null, 0, null);
    /** What becomes of a request whose connection is gone. */
    private static final Outgoing NOTHING = STOP;

    private void run() throws IOException {
        BlockingQueue<Outgoing> outbox = new LinkedBlockingQueue<>();
        try (Socket socket = new Socket()) {
            socket.connect(server, 10_000);
            Link link = new Link(socket, key, false, 6);
            ByteArrayOutputStream hello = new ByteArrayOutputStream();
            Protocol.putString(hello, build);
            Protocol.putString(hello, name);
            Protocol.putInt(hello, threads);
            link.send(Protocol.HELLO, hello.toByteArray(), false);

            Link.Message welcome = link.receive();
            if (welcome.type() == Protocol.REFUSED) {
                throw new IOException("the server refused: " + Protocol.getString(welcome.body()));
            }
            if (welcome.type() != Protocol.WELCOME) {
                throw new IOException("expected a welcome");
            }
            boolean decorated = welcome.body().get() == 1;
            boolean fast = welcome.body().get() == 1;
            Path datapack = datapack(link, Protocol.getString(welcome.body()));
            GeneratorService generators = shared.service(this, datapack, decorated, fast);
            Thread writer = new Thread(() -> write(link, outbox), "oxide-share-send");
            writer.setDaemon(true);
            writer.start();
            outbox.add(new Outgoing(Protocol.READY, new byte[0], 0, null));

            PaletteNames names = new PaletteNames();
            Map<Integer, Dimension> dimensions = new ConcurrentHashMap<>();
            long since = System.nanoTime();
            int asked = 0;
            while (true) {
                Link.Message message = link.receive();
                ByteBuffer body = message.body();
                switch (message.type()) {
                    case Protocol.DIMENSION -> {
                        int index = body.getInt();
                        long seed = body.getLong();
                        Dimension dimension = new Dimension(index, Protocol.getString(body), seed);
                        dimensions.put(index, dimension);
                        try {
                            generators.openHandle(seed, dimension.name());
                        } catch (RuntimeException e) {
                            log("cannot generate " + dimension.name() + ": " + e.getMessage());
                        }
                    }
                    case Protocol.REQUEST -> {
                        int id = body.getInt();
                        Dimension dimension = dimensions.get(body.getInt());
                        int x = body.getInt();
                        int z = body.getInt();
                        asked++;
                        long came = System.nanoTime();
                        shared.pool.execute(() -> outbox.add(!link.isOpen() ? NOTHING : generate(generators, names, dimension, id, x, z, decorated, came)));
                    }
                    case Protocol.READY -> {
                        link.working();
                        outbox.add(new Outgoing(Protocol.READY, new byte[0], 0, null));
                        log(name + " is connected, for " + threads + " threads");
                    }
                    case Protocol.PING -> outbox.add(new Outgoing(Protocol.PING, new byte[0], 0, null));
                    default -> throw new IOException("unknown message " + message.type());
                }
                long now = System.nanoTime();
                if (now - since > TimeUnit.MINUTES.toNanos(1)) {
                    if (asked > 0) {
                        log(name + ": " + asked + " chunks in the last minute");
                    }
                    asked = 0;
                    since = now;
                }
            }
        } finally {
            outbox.add(STOP);
        }
    }

    private static Outgoing generate(GeneratorService service, PaletteNames names, Dimension dimension,
                                     int id, int x, int z, boolean decorated, long came) {
        long waited = System.nanoTime() - came;
        try {
            OxideNative.Handle handle = service.openHandle(dimension.seed(), dimension.name());
            GeneratedChunk chunk = GeneratedChunk.generate(handle, names, x, z, decorated);
            return new Outgoing(Protocol.CHUNK, id, null, dimension.index(), chunk, waited, System.nanoTime());
        } catch (RuntimeException e) {
            log("could not generate chunk " + x + ", " + z + ": " + e.getMessage());
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            Protocol.putInt(out, id);
            Protocol.putString(out, String.valueOf(e.getMessage()));
            return new Outgoing(Protocol.FAILED, out.toByteArray(), 0, null);
        }
    }

    /** The only sender, so names always go ahead of the first chunk that uses them. */
    private static void write(Link link, BlockingQueue<Outgoing> outbox) {
        Terrain terrain = new Terrain();
        Map<Integer, Integer> blocksSent = new ConcurrentHashMap<>();
        Map<Integer, Integer> biomesSent = new ConcurrentHashMap<>();
        try {
            while (true) {
                Outgoing next = outbox.take();
                if (next.type() == 0) {
                    return;
                }
                byte[] body = next.body();
                if (next.chunk() != null) {
                    names(link, blocksSent, next.dimension(), 0, next.chunk().blockNames());
                    names(link, biomesSent, next.dimension(), 1, next.chunk().biomeNames());
                    long waited = next.waited() + System.nanoTime() - next.ready();
                    body = Protocol.encode(terrain, next.id(), next.chunk());
                    ByteBuffer.wrap(body).putInt(Protocol.WAIT_AT, (int) Math.min(Integer.MAX_VALUE, waited / 1000));
                }
                link.send(next.type(), body, !outbox.isEmpty());
            }
        } catch (IOException e) {
            link.close();
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    private static void names(Link link, Map<Integer, Integer> sent, int dimension, int biomes, String[] names) throws IOException {
        int from = sent.getOrDefault(dimension, 0);
        if (from >= names.length) {
            return;
        }
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        Protocol.putInt(out, dimension);
        out.write(biomes);
        Protocol.putInt(out, from);
        Protocol.putInt(out, names.length - from);
        for (int i = from; i < names.length; i++) {
            Protocol.putString(out, names[i]);
        }
        link.send(Protocol.NAMES, out.toByteArray(), true);
        sent.put(dimension, names.length);
    }

    /** The server's datapack, fetched unless the last one kept is the same. */
    private Path datapack(Link link, String hash) throws IOException {
        synchronized (shared) {
            return fetchDatapack(link, hash);
        }
    }

    private Path fetchDatapack(Link link, String hash) throws IOException {
        if (!hash.matches("[0-9a-f]{64}")) {
            throw new IOException("bad datapack hash");
        }
        Path kept = cache.resolve("datapack-" + hash);
        if (Files.isDirectory(kept) && Protocol.hash(kept).equals(hash)) {
            return kept;
        }
        log("fetching the server's datapack");
        link.send(Protocol.DATAPACK, new byte[0], false);
        Link.Message message = link.receive();
        while (message.type() == Protocol.PING) {
            message = link.receive();
        }
        if (message.type() != Protocol.DATAPACK) {
            throw new IOException("expected the datapack");
        }
        byte[] zipped = new byte[message.body().remaining()];
        message.body().get(zipped);
        Files.createDirectories(cache);
        Path fresh = Files.createTempDirectory(cache, "new-");
        Protocol.unzip(zipped, fresh);
        if (!Protocol.hash(fresh).equals(hash)) {
            throw new IOException("the datapack arrived damaged");
        }
        if (Files.exists(kept)) {
            return fresh;
        }
        return Files.move(fresh, kept, StandardCopyOption.ATOMIC_MOVE);
    }

    private final class Host implements GeneratorHost {
        private final Map<String, String> settings;
        private final Path directory;

        Host(Path datapack, boolean decorated, boolean fast) throws IOException {
            this.settings = Map.of("datapack-path", datapack.toAbsolutePath().toString(),
                    "native-decoration", String.valueOf(decorated), "fast-terrain", String.valueOf(fast));
            // Extracting the library here replaces the file, which leaves one already loaded alone.
            this.directory = cache.resolve("build-" + build.substring(0, 16));
        }

        @Override
        public String setting(String key, String fallback) {
            return settings.getOrDefault(key, fallback);
        }

        @Override
        public Path dataDirectory() {
            return directory;
        }

        @Override
        public void info(String message) {
            log(message);
        }

        @Override
        public void warn(String message) {
            log(message);
        }
    }
}
