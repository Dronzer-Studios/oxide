package dev.oxide.plugin.share;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import dev.oxide.plugin.generator.GeneratedChunk;
import dev.oxide.plugin.generator.GeneratorHost;
import dev.oxide.plugin.generator.GeneratorService;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

/** The server must end up with the right chunk whatever a helper does. */
@Timeout(30)
class ShareServerTest {

    private static final String WORLD = "minecraft:overworld";
    private static final String[] BLOCKS = {"minecraft:air", "minecraft:stone"};
    private static final int BUSY = 1000;

    @TempDir
    Path directory;
    private int port;
    private ShareServer server;
    private final AtomicInteger madeHere = new AtomicInteger();

    @BeforeEach
    void start() throws IOException {
        Files.createDirectories(directory.resolve("datapack/data"));
        Files.writeString(directory.resolve("datapack/version.json"), "{}");
        try (ServerSocket free = new ServerSocket(0)) {
            port = free.getLocalPort();
        }
        Map<String, String> settings = Map.of("share-port", String.valueOf(port), "share-address", "127.0.0.1",
                "datapack-path", directory.resolve("datapack").toString());
        server = ShareServer.start(new GeneratorService(new GeneratorHost() {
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
            }

            @Override
            public void warn(String message) {
            }
        }), System.getLogger("test"));
        assertNotNull(server);
        server.wants(WORLD, 5L);
    }

    /** Every chunk has one block, whose place depends on where the chunk is. */
    private static GeneratedChunk chunk(int x, int z) {
        short[] blocks = new short[4096];
        blocks[(x * 31 + z) & 4095] = 1;
        return new GeneratedChunk(BLOCKS, new short[1][], new long[1][], new short[][] {blocks},
                new String[] {"minecraft:plains"}, new short[64], "");
    }

    private enum Manner { GOOD, WRONG, BROKEN, SILENT, LEAVES, SAYS_FAILED }

    private Link join(byte[] key, String build) throws IOException {
        Link link = new Link(new Socket("127.0.0.1", port), key, false, 6);
        ByteArrayOutputStream hello = new ByteArrayOutputStream();
        Protocol.putString(hello, build);
        Protocol.putString(hello, "tester");
        Protocol.putInt(hello, 8);
        link.send(Protocol.HELLO, hello.toByteArray(), false);
        return link;
    }

    private void help(Manner manner) throws Exception {
        Link link = join(ShareServer.readKey(directory.resolve("share.key")), Protocol.build());
        assertEquals(Protocol.WELCOME, link.receive().type());
        link.send(Protocol.READY, new byte[0], false);
        Link.Message dimension = link.receive();
        assertEquals(Protocol.DIMENSION, dimension.type());
        assertEquals(0, dimension.body().getInt());
        assertEquals(5L, dimension.body().getLong());
        assertEquals(WORLD, Protocol.getString(dimension.body()));
        assertEquals(Protocol.READY, link.receive().type());
        for (int biomes = 0; biomes < 2; biomes++) {
            ByteArrayOutputStream names = new ByteArrayOutputStream();
            String[] all = biomes == 1 ? new String[] {"minecraft:plains"} : BLOCKS;
            Protocol.putInt(names, 0);
            names.write(biomes);
            Protocol.putInt(names, 0);
            Protocol.putInt(names, all.length);
            for (String name : all) {
                Protocol.putString(names, name);
            }
            link.send(Protocol.NAMES, names.toByteArray(), false);
        }
        link.send(Protocol.READY, new byte[0], false);
        Terrain terrain = new Terrain();
        Thread helper = new Thread(() -> {
            try {
                for (int asked = 0; ; ) {
                    Link.Message message = link.receive();
                    if (message.type() != Protocol.REQUEST) {
                        continue;
                    }
                    asked++;
                    ByteBuffer body = message.body();
                    int id = body.getInt();
                    body.getInt();
                    int x = body.getInt();
                    int z = body.getInt();
                    switch (manner) {
                        case GOOD -> link.send(Protocol.CHUNK, Protocol.encode(terrain, id, chunk(x, z)), false);
                        case WRONG -> link.send(Protocol.CHUNK, Protocol.encode(terrain, id, chunk(x, z + 1)), false);
                        case BROKEN -> link.send(Protocol.CHUNK, Arrays.copyOf(Protocol.encode(terrain, id, chunk(x, z)), 18), false);
                        case SAYS_FAILED -> {
                            ByteArrayOutputStream out = new ByteArrayOutputStream();
                            Protocol.putInt(out, id);
                            Protocol.putString(out, "no");
                            link.send(Protocol.FAILED, out.toByteArray(), false);
                        }
                        case LEAVES -> {
                            if (asked == 5) {
                                link.close();
                            }
                        }
                        case SILENT -> { }
                    }
                }
            } catch (IOException e) {
                // The server hung up, or this did.
            }
        });
        helper.setDaemon(true);
        helper.start();
        for (int i = 0; !server.wants(WORLD, 5L); i++) {
            assertTrue(i < 500, "the helper never joined");
            Thread.sleep(10);
        }
    }

    /** Offers a tile of chunks, and checks each that was taken comes back right. Returns how many were. */
    private int ask(int base) throws Exception {
        List<CompletableFuture<GeneratedChunk>> chunks = new ArrayList<>();
        for (int i = 0; i < 40; i++) {
            int x = base + i % 8;
            int z = i / 8;
            chunks.add(server.offer(WORLD, 5L, x, z, BUSY, () -> {
                madeHere.incrementAndGet();
                return chunk(x, z);
            }));
        }
        int taken = 0;
        for (int i = 0; i < 40; i++) {
            if (chunks.get(i) != null) {
                taken++;
                assertTrue(chunk(base + i % 8, i / 8).sameAs(chunks.get(i).get(10, TimeUnit.SECONDS)));
            }
        }
        return taken;
    }

    @Test
    void aGoodHelperDoesTheWork() throws Exception {
        help(Manner.GOOD);
        assertTrue(ask(0) > 10);
        assertEquals(8, madeHere.get(), "only the first chunks are made here as well, to compare");
        madeHere.set(0);
        assertTrue(ask(800) > 10);
        assertEquals(0, madeHere.get());
    }

    @Test
    void anIdleServerKeepsItsChunks() throws Exception {
        help(Manner.GOOD);
        assertNull(server.offer(WORLD, 5L, 0, 0, 0, () -> chunk(0, 0)));
    }

    @Test
    void aWrongChunkIsReplacedAndTheHelperBanned() throws Exception {
        help(Manner.WRONG);
        ask(0);
        Thread.sleep(200);
        assertFalse(server.wants(WORLD, 5L));
        Link again = join(ShareServer.readKey(directory.resolve("share.key")), Protocol.build());
        assertEquals(Protocol.REFUSED, again.receive().type());
    }

    @Test
    void aBrokenChunkIsReplaced() throws Exception {
        help(Manner.BROKEN);
        assertTrue(ask(0) > 0);
        Thread.sleep(200);
        assertFalse(server.wants(WORLD, 5L));
    }

    @Test
    void aSilentHelperOnlyCostsTime() throws Exception {
        help(Manner.SILENT);
        assertTrue(ask(0) > 0);
    }

    @Test
    void aHelperThatLeavesLosesNoChunks() throws Exception {
        help(Manner.LEAVES);
        assertTrue(ask(0) > 0);
        assertFalse(server.wants(WORLD, 5L));
    }

    @Test
    void aFailureIsMadeHere() throws Exception {
        help(Manner.SAYS_FAILED);
        assertTrue(ask(0) > 0);
        assertTrue(server.wants(WORLD, 5L));
    }

    @Test
    void anotherJarIsRefused() throws Exception {
        Link link = join(ShareServer.readKey(directory.resolve("share.key")), "0".repeat(64));
        assertEquals(Protocol.REFUSED, link.receive().type());
    }

    @Test
    void aWrongKeyGetsNoAnswer() throws Exception {
        Link link = join(new byte[32], Protocol.build());
        org.junit.jupiter.api.Assertions.assertThrows(IOException.class, link::receive);
    }
}
