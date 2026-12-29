package dev.oxide.plugin.share;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import dev.oxide.plugin.generator.GeneratedChunk;
import java.io.IOException;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Random;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

class LinkTest {

    private record Pair(Link server, Link helper) {
    }

    private static Pair connect(byte[] serverKey, byte[] helperKey) throws Exception {
        try (ServerSocket listening = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
            Socket out = new Socket(listening.getInetAddress(), listening.getLocalPort());
            Socket in = listening.accept();
            CompletableFuture<Link> server = CompletableFuture.supplyAsync(() -> {
                try {
                    return new Link(in, serverKey, true, 6);
                } catch (IOException e) {
                    throw new IllegalStateException(e);
                }
            });
            Link helper = new Link(out, helperKey, false, 6);
            return new Pair(server.get(), helper);
        }
    }

    @Test
    void messagesOfEverySizeArriveInOrderBothWays() throws Exception {
        Pair pair = connect(new byte[32], new byte[32]);
        Random random = new Random(7);
        int[] sizes = {0, 1, 100, 65535, 65536, 65537, 3_000_000, 5};
        byte[][] sent = new byte[sizes.length][];
        for (int i = 0; i < sizes.length; i++) {
            sent[i] = new byte[sizes[i]];
            // Both what compresses and what does not.
            if (i % 2 == 0) {
                random.nextBytes(sent[i]);
            }
        }
        for (Link[] way : new Link[][] {{pair.server, pair.helper}, {pair.helper, pair.server}}) {
            CompletableFuture<Void> sender = CompletableFuture.runAsync(() -> {
                try {
                    way[0].send(1, new byte[3], false);
                    for (int i = 0; i < sent.length; i++) {
                        way[0].send(i + 1, sent[i], i + 1 < sent.length);
                    }
                } catch (IOException e) {
                    throw new IllegalStateException(e);
                }
            });
            assertEquals(3, way[1].receive().body().remaining());
            for (int i = 0; i < sent.length; i++) {
                Link.Message message = way[1].receive();
                assertEquals(i + 1, message.type());
                byte[] body = new byte[message.body().remaining()];
                message.body().get(body);
                assertArrayEquals(sent[i], body);
            }
            sender.get();
        }
    }

    @Test
    void aPeerWithAnotherKeyIsTurnedAway() throws Exception {
        byte[] other = new byte[32];
        other[31] = 1;
        Pair pair = connect(new byte[32], other);
        pair.helper.send(Protocol.HELLO, new byte[10], false);
        assertThrows(IOException.class, pair.server::receive);
    }

    @Test
    void aFirstMessageCannotBeLarge() throws Exception {
        Pair pair = connect(new byte[32], new byte[32]);
        byte[] noise = new byte[1 << 14];
        new Random(1).nextBytes(noise);
        pair.helper.send(Protocol.HELLO, noise, false);
        assertThrows(IOException.class, pair.server::receive);
    }

    private static GeneratedChunk chunk(String[] names, int a, int b) {
        short[][] palettes = {{(short) a}, {(short) a, (short) b}, null};
        long[] words = new long[GeneratedChunk.packedLongs(2)];
        words[3] = 0x1010L;
        short[] raw = new short[4096];
        java.util.Arrays.fill(raw, (short) a);
        raw[9] = (short) b;
        return new GeneratedChunk(names, palettes, new long[][] {{}, words, null}, new short[][] {null, null, raw},
                new String[] {"minecraft:plains"}, new short[192], "pp 1 2 3\n");
    }

    @Test
    void aChunkSurvivesTheTripAndIsComparedByName() {
        GeneratedChunk chunk = chunk(new String[] {"air", "stone", "dirt"}, 1, 2);
        ByteBuffer in = ByteBuffer.wrap(Protocol.encode(new Terrain(), 42, chunk));
        assertEquals(42, in.getInt());
        GeneratedChunk back = Protocol.decode(Protocol.unpack(new Terrain(), in), chunk.blockNames(), chunk.biomeNames());
        assertFalse(in.hasRemaining());
        assertTrue(chunk.sameAs(back));
        assertTrue(chunk.sameAs(chunk(new String[] {"stone", "dirt"}, 0, 1)));
        assertFalse(chunk.sameAs(chunk(new String[] {"air", "stone", "dirt"}, 1, 0)));
    }

    @Test
    void chunksPackedInARowComeBackAsTheyWere() {
        java.util.Random random = new java.util.Random(4);
        Terrain out = new Terrain();
        Terrain in = new Terrain();
        String[] names = new String[5000];
        java.util.Arrays.setAll(names, i -> "block" + i);
        for (int round = 0; round < 40; round++) {
            // From one block to more than a section's palette holds, in runs from long to none.
            int kinds = new int[] {1, 2, 17, 200, 5000}[round % 5];
            int run = new int[] {4096, 50, 1}[round % 3];
            short[] blocks = new short[24 * GeneratedChunk.SECTION_BLOCKS];
            for (int i = 0; i < blocks.length; ) {
                int to = Math.min(blocks.length, i + 1 + random.nextInt(run));
                java.util.Arrays.fill(blocks, i, to, (short) random.nextInt(kinds));
                i = to;
            }
            short[] biomes = new short[24 * GeneratedChunk.SECTION_BIOMES];
            for (int i = 0; i < biomes.length; i++) {
                biomes[i] = (short) random.nextInt(60);
            }
            GeneratedChunk chunk = GeneratedChunk.pack(names, blocks, names, biomes, "extras " + round);
            assertArrayEquals(blocks, chunk.unpack());
            ByteBuffer body = ByteBuffer.wrap(Protocol.encode(out, round, chunk));
            assertEquals(round, body.getInt());
            GeneratedChunk back = Protocol.decode(Protocol.unpack(in, body), names, names);
            assertFalse(body.hasRemaining());
            assertArrayEquals(blocks, back.unpack());
            assertArrayEquals(biomes, back.biomes());
            assertEquals(chunk.extras(), back.extras());
        }
    }

    @Test
    void anIndexPastTheNamesIsRefused() {
        GeneratedChunk chunk = chunk(new String[] {"air", "stone", "dirt"}, 1, 2);
        ByteBuffer in = ByteBuffer.wrap(Protocol.encode(new Terrain(), 1, chunk));
        in.getInt();
        assertThrows(IllegalArgumentException.class,
                () -> Protocol.decode(Protocol.unpack(new Terrain(), in), new String[] {"air", "stone"}, chunk.biomeNames()));
    }

    @Test
    void theDatapackArrivesAsItWasAndCannotLeaveItsDirectory(@TempDir Path directory) throws Exception {
        Path from = Files.createDirectories(directory.resolve("from/data/a"));
        Files.writeString(from.resolve("b.json"), "{}");
        Files.writeString(directory.resolve("from/version.json"), "1");
        Path to = directory.resolve("to");
        Protocol.unzip(Protocol.zip(directory.resolve("from")), to);
        assertEquals(Protocol.hash(directory.resolve("from")), Protocol.hash(to));

        java.io.ByteArrayOutputStream bytes = new java.io.ByteArrayOutputStream();
        try (java.util.zip.ZipOutputStream zip = new java.util.zip.ZipOutputStream(bytes)) {
            zip.putNextEntry(new java.util.zip.ZipEntry("../escaped"));
            zip.write(1);
        }
        assertThrows(IOException.class, () -> Protocol.unzip(bytes.toByteArray(), directory.resolve("safe")));
        assertFalse(Files.exists(directory.resolve("escaped")));
    }
}
