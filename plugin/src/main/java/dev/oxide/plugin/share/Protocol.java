package dev.oxide.plugin.share;

import dev.oxide.plugin.generator.GeneratedChunk;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.UncheckedIOException;
import java.nio.BufferUnderflowException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.GeneralSecurityException;
import java.security.MessageDigest;
import java.util.HexFormat;
import java.util.List;
import java.util.stream.Stream;
import java.util.zip.ZipEntry;
import java.util.zip.ZipInputStream;
import java.util.zip.ZipOutputStream;

/** What a server and its helpers say to each other, inside a {@link Link}. */
final class Protocol {

    /** Helper: build, name, threads. */
    static final int HELLO = 1;
    /** Server: decorated, fast terrain, datapack hash. */
    static final int WELCOME = 2;
    /** Helper: send me the datapack. Server: the datapack, zipped. */
    static final int DATAPACK = 3;
    /** Helper: has the datapack. Server: that is every dimension so far. Helper: they are open, send work. */
    static final int READY = 4;
    /** Server: index, seed and name of a dimension. */
    static final int DIMENSION = 5;
    /** Server: request id, dimension index, chunk x and z. */
    static final int REQUEST = 6;
    /** Helper: dimension index, whether they are biomes, first index, names. */
    static final int NAMES = 7;
    /** Helper: request id, microseconds the request and then the chunk stood in a queue there, chunk. */
    static final int CHUNK = 8;
    /** Helper: request id, reason. */
    static final int FAILED = 9;
    static final int PING = 10;
    /** Peer, instead of a hello: only wants to watch. Server: an update for the console, as JSON. */
    static final int WATCH = 12;
    /** Server: why the helper may not join. */
    static final int REFUSED = 11;

    private static final int RAW = 0;

    private Protocol() {
    }

    static void putString(ByteArrayOutputStream out, String s) {
        byte[] bytes = s.getBytes(StandardCharsets.UTF_8);
        putInt(out, bytes.length);
        out.writeBytes(bytes);
    }

    static String getString(ByteBuffer in) {
        byte[] bytes = new byte[checked(in, in.getInt(), 1)];
        in.get(bytes);
        return new String(bytes, StandardCharsets.UTF_8);
    }

    static void putInt(ByteArrayOutputStream out, int v) {
        out.writeBytes(ByteBuffer.allocate(4).putInt(v).array());
    }

    static void putLong(ByteArrayOutputStream out, long v) {
        out.writeBytes(ByteBuffer.allocate(8).putLong(v).array());
    }

    private static int checked(ByteBuffer in, int count, int size) {
        if (count < 0 || (long) count * size > in.remaining()) {
            throw new BufferUnderflowException();
        }
        return count;
    }

    /** Where in a {@link #CHUNK} the time in queues goes, which is only known as it is sent. */
    static final int WAIT_AT = 4;

    /** Everything but the names, which go ahead in {@link #NAMES} as they first turn up. */
    static byte[] encode(int id, GeneratedChunk chunk) {
        byte[] extras = chunk.extras().getBytes(StandardCharsets.UTF_8);
        int size = 20 + extras.length + chunk.biomes().length * 2;
        for (int s = 0; s < chunk.palettes().length; s++) {
            size += 2 + (chunk.raw()[s] != null ? chunk.raw()[s].length * 2
                    : chunk.palettes()[s].length * 2 + chunk.packed()[s].length * 8);
        }
        ByteBuffer out = ByteBuffer.allocate(size);
        out.putInt(id).putInt(0).putInt(chunk.palettes().length);
        for (int s = 0; s < chunk.palettes().length; s++) {
            if (chunk.raw()[s] != null) {
                out.putShort((short) RAW);
                putShorts(out, chunk.raw()[s]);
            } else {
                out.putShort((short) chunk.palettes()[s].length);
                putShorts(out, chunk.palettes()[s]);
                out.asLongBuffer().put(chunk.packed()[s]);
                out.position(out.position() + chunk.packed()[s].length * 8);
            }
        }
        out.putInt(chunk.biomes().length);
        putShorts(out, chunk.biomes());
        out.putInt(extras.length).put(extras);
        return out.array();
    }

    /** Reads what follows the id. Every index is checked against the names, so a bad chunk throws here. */
    static GeneratedChunk decode(ByteBuffer in, String[] blockNames, String[] biomeNames) {
        in.getInt(); // Time in queues.
        int sections = checked(in, in.getInt(), 2);
        short[][] palettes = new short[sections][];
        long[][] packed = new long[sections][];
        short[][] raw = new short[sections][];
        for (int s = 0; s < sections; s++) {
            int n = Short.toUnsignedInt(in.getShort());
            if (n == RAW) {
                raw[s] = getShorts(in, GeneratedChunk.SECTION_BLOCKS, blockNames.length);
                continue;
            }
            if (n > 256) {
                throw new IllegalArgumentException("section palette of " + n);
            }
            palettes[s] = getShorts(in, n, blockNames.length);
            packed[s] = new long[checked(in, GeneratedChunk.packedLongs(n), 8)];
            in.asLongBuffer().get(packed[s]);
            in.position(in.position() + packed[s].length * 8);
        }
        short[] biomes = getShorts(in, in.getInt(), biomeNames.length);
        if (biomes.length != sections * GeneratedChunk.SECTION_BIOMES) {
            throw new IllegalArgumentException(biomes.length + " biomes for " + sections + " sections");
        }
        return new GeneratedChunk(blockNames, palettes, packed, raw, biomeNames, biomes, getString(in));
    }

    private static void putShorts(ByteBuffer out, short[] values) {
        out.asShortBuffer().put(values);
        out.position(out.position() + values.length * 2);
    }

    private static short[] getShorts(ByteBuffer in, int count, int limit) {
        short[] values = new short[checked(in, count, 2)];
        in.asShortBuffer().get(values);
        in.position(in.position() + count * 2);
        for (short value : values) {
            if (Short.toUnsignedInt(value) >= limit) {
                throw new IllegalArgumentException("unknown name " + Short.toUnsignedInt(value));
            }
        }
        return values;
    }

    /** What both sides must have in common: this jar, with the native library inside it. */
    static String build() {
        try {
            Path jar = Path.of(Protocol.class.getProtectionDomain().getCodeSource().getLocation().toURI());
            MessageDigest digest = MessageDigest.getInstance("SHA-256");
            if (Files.isRegularFile(jar)) {
                digest.update(Files.readAllBytes(jar));
            } else {
                hashTree(jar, digest);
            }
            return HexFormat.of().formatHex(digest.digest());
        } catch (java.net.URISyntaxException | GeneralSecurityException | IOException e) {
            throw new IllegalStateException("could not identify this build", e);
        }
    }

    static String hash(Path directory) throws IOException {
        try {
            MessageDigest digest = MessageDigest.getInstance("SHA-256");
            hashTree(directory, digest);
            return HexFormat.of().formatHex(digest.digest());
        } catch (GeneralSecurityException e) {
            throw new IOException(e);
        }
    }

    private static void hashTree(Path directory, MessageDigest digest) throws IOException {
        for (Path file : files(directory)) {
            byte[] bytes = Files.readAllBytes(file);
            digest.update((name(directory, file) + "\0" + bytes.length + "\0").getBytes(StandardCharsets.UTF_8));
            digest.update(bytes);
        }
    }

    private static List<Path> files(Path directory) throws IOException {
        try (Stream<Path> tree = Files.walk(directory)) {
            return tree.filter(Files::isRegularFile)
                    .sorted((a, b) -> name(directory, a).compareTo(name(directory, b))).toList();
        }
    }

    private static String name(Path directory, Path file) {
        return directory.relativize(file).toString().replace('\\', '/');
    }

    static byte[] zip(Path directory) {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        try (ZipOutputStream zip = new ZipOutputStream(out)) {
            for (Path file : files(directory)) {
                zip.putNextEntry(new ZipEntry(name(directory, file)));
                Files.copy(file, zip);
                zip.closeEntry();
            }
        } catch (IOException e) {
            throw new UncheckedIOException(e);
        }
        return out.toByteArray();
    }

    /** Unpacks into a new directory, refusing names that would leave it. */
    static void unzip(byte[] zipped, Path directory) throws IOException {
        Files.createDirectories(directory);
        Path root = directory.toAbsolutePath().normalize();
        try (InputStream bytes = new ByteArrayInputStream(zipped); ZipInputStream zip = new ZipInputStream(bytes)) {
            for (ZipEntry entry = zip.getNextEntry(); entry != null; entry = zip.getNextEntry()) {
                Path file = root.resolve(entry.getName()).normalize();
                if (!file.startsWith(root) || entry.isDirectory()) {
                    throw new IOException("bad file name in the datapack: " + entry.getName());
                }
                Files.createDirectories(file.getParent());
                Files.copy(zip, file);
            }
        }
    }
}
