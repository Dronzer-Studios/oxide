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
 * [--name NAME] [--key-file FILE]}. The key is the server's {@code vertex/oxide/share.key}, in the
 * file named or in {@code OXIDE_SHARE_KEY}. Everything else comes from the server. Stop it any
 * time; the server carries on without it.
 */
public final class ShareHelper {

    private final InetSocketAddress server;
    private final byte[] key;
    private final int threads;
    private final String name;
    private final Path cache;
    private final String build = Protocol.build();

    private ShareHelper(InetSocketAddress server, byte[] key, int threads, String name, Path cache) {
        this.server = server;
        this.key = key;
        this.threads = threads;
        this.name = name;
        this.cache = cache;
    }

    public static void main(String[] args) throws Exception {
        String address = null;
        int threads = Runtime.getRuntime().availableProcessors();
        String name = java.net.InetAddress.getLocalHost().getHostName();
        String key = System.getenv("OXIDE_SHARE_KEY");
        for (int i = 0; i < args.length; i++) {
            switch (args[i]) {
                case "--threads" -> threads = Math.max(1, Integer.parseInt(args[++i]));
                case "--name" -> name = args[++i];
                case "--key-file" -> key = Files.readString(Path.of(args[++i]));
                default -> address = args[i];
            }
        }
        int colon = address == null ? -1 : address.lastIndexOf(':');
        if (colon < 1 || key == null) {
            System.err.println("usage: java -jar Oxide.jar <host:port> [--threads N] [--name NAME] [--key-file FILE]\n"
                    + "The key is the server's vertex/oxide/share.key; without --key-file it is read from OXIDE_SHARE_KEY.");
            System.exit(2);
        }
        String host = address.substring(0, colon);
        int port = Integer.parseInt(address.substring(colon + 1));
        Path cache = Path.of(System.getProperty("user.home"), ".cache", "oxide-share");
        byte[] secret = ShareServer.parseKey(key);
        int wait = 1;
        while (true) {
            long begun = System.nanoTime();
            try {
                new ShareHelper(new InetSocketAddress(host, port), secret, threads, name, cache).run();
            } catch (java.io.EOFException e) {
                log("not connected: the server hung up; if this repeats, check that the key is the server's");
            } catch (IOException | RuntimeException e) {
                log("not connected: " + e.getMessage());
            }
            wait = System.nanoTime() - begun > TimeUnit.MINUTES.toNanos(1) ? 1 : Math.min(30, wait * 2);
            Thread.sleep(wait * 1000L);
        }
    }

    private static void log(String message) {
        System.out.println(LocalTime.now().truncatedTo(ChronoUnit.SECONDS) + " " + message);
    }

    private record Dimension(int index, String name, long seed) {
    }

    private record Outgoing(int type, byte[] body, int dimension, GeneratedChunk chunk) {
    }

    private void run() throws IOException {
        ExecutorService pool = null;
        GeneratorService service = null;
        Thread writer = null;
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
            GeneratorService generators = new GeneratorService(new Host(datapack, decorated, fast));
            service = generators;
            pool = Executors.newFixedThreadPool(threads, task -> {
                Thread thread = new Thread(task, "oxide-share-generate");
                thread.setDaemon(true);
                thread.setPriority(Thread.MIN_PRIORITY);
                return thread;
            });
            writer = new Thread(() -> write(link, outbox), "oxide-share-send");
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
                        pool.execute(() -> outbox.add(generate(generators, names, dimension, id, x, z, decorated)));
                    }
                    case Protocol.READY -> {
                        link.working();
                        outbox.add(new Outgoing(Protocol.READY, new byte[0], 0, null));
                        log("connected; generating with " + threads + " threads");
                    }
                    case Protocol.PING -> outbox.add(new Outgoing(Protocol.PING, new byte[0], 0, null));
                    default -> throw new IOException("unknown message " + message.type());
                }
                long now = System.nanoTime();
                if (now - since > TimeUnit.MINUTES.toNanos(1)) {
                    if (asked > 0) {
                        log(asked + " chunks in the last minute");
                    }
                    asked = 0;
                    since = now;
                }
            }
        } finally {
            outbox.add(new Outgoing(0, null, 0, null));
            if (pool != null) {
                pool.shutdownNow();
                try {
                    // The library is unloaded next, which no thread may be inside of.
                    if (pool.awaitTermination(30, TimeUnit.SECONDS)) {
                        service.closeAll();
                    }
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
            }
        }
    }

    private static Outgoing generate(GeneratorService service, PaletteNames names, Dimension dimension,
                                     int id, int x, int z, boolean decorated) {
        try {
            OxideNative.Handle handle = service.openHandle(dimension.seed(), dimension.name());
            GeneratedChunk chunk = GeneratedChunk.generate(handle, names, x, z, decorated);
            return new Outgoing(Protocol.CHUNK, Protocol.encode(id, chunk), dimension.index(), chunk);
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
        Map<Integer, Integer> blocksSent = new ConcurrentHashMap<>();
        Map<Integer, Integer> biomesSent = new ConcurrentHashMap<>();
        try {
            while (true) {
                Outgoing next = outbox.take();
                if (next.type() == 0) {
                    return;
                }
                if (next.chunk() != null) {
                    names(link, blocksSent, next.dimension(), 0, next.chunk().blockNames());
                    names(link, biomesSent, next.dimension(), 1, next.chunk().biomeNames());
                }
                link.send(next.type(), next.body(), !outbox.isEmpty());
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
