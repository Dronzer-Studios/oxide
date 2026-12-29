package dev.oxide.plugin.generator;

import dev.oxide.plugin.ffi.OxideNative;

import java.lang.foreign.Arena;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.ValueLayout;
import java.util.Arrays;

/**
 * One generated chunk, packed per section and ready to hand to a server or to another machine.
 *
 * <p>A section is either a palette with vanilla's bit-storage longs, or {@code raw} indices when it
 * holds more states than a section palette can. Indices are into {@code blockNames}.
 *
 * @param extras what decoration left besides blocks, as {@code oxide_take_chunk_extras} lines
 */
public record GeneratedChunk(String[] blockNames, short[][] palettes, long[][] packed, short[][] raw,
                             String[] biomeNames, short[] biomes, String extras) {

    public static final int SECTION_BLOCKS = 4096;
    public static final int SECTION_BIOMES = 64;
    private static final int MAX_LOCAL_PALETTE = 256;
    private static final int MAX_PACKED_LONGS = 512;

    /**
     * What the native side writes a chunk into. A generating thread keeps one set: allocating it
     * per chunk cleared some 400 KiB that the native side then overwrote.
     */
    private static final class Buffers {
        final int sections;
        final MemorySegment blocks;
        final MemorySegment biomes;
        final MemorySegment counts;
        final MemorySegment palettes;
        final MemorySegment packed;

        Buffers(int sections) {
            this.sections = sections;
            Arena arena = Arena.ofAuto();
            this.blocks = arena.allocate((long) sections * SECTION_BLOCKS * Short.BYTES, Long.BYTES);
            this.biomes = arena.allocate((long) sections * SECTION_BIOMES * Short.BYTES, Long.BYTES);
            this.counts = arena.allocate((long) sections * Short.BYTES, Long.BYTES);
            this.palettes = arena.allocate((long) sections * MAX_LOCAL_PALETTE * Short.BYTES, Long.BYTES);
            this.packed = arena.allocate((long) sections * MAX_PACKED_LONGS * Long.BYTES, Long.BYTES);
        }
    }

    private static final ThreadLocal<Buffers> BUFFERS = new ThreadLocal<>();

    /** Generates a chunk on this thread. */
    public static GeneratedChunk generate(OxideNative.Handle handle, PaletteNames names, int x, int z, boolean decorated) {
        int sections = handle.height() / 16;
        Buffers buffers = BUFFERS.get();
        if (buffers == null || buffers.sections < sections) {
            buffers = new Buffers(sections);
            BUFFERS.set(buffers);
        }
        MemorySegment blocks = buffers.blocks.asSlice(0, (long) sections * SECTION_BLOCKS * Short.BYTES);
        MemorySegment biomes = buffers.biomes.asSlice(0, (long) sections * SECTION_BIOMES * Short.BYTES);
        handle.generateChunk(x, z, blocks, biomes);
        String extras = decorated ? handle.takeChunkExtras(x, z) : "";

        MemorySegment counts = buffers.counts.asSlice(0, (long) sections * Short.BYTES);
        MemorySegment palettes = buffers.palettes.asSlice(0, (long) sections * MAX_LOCAL_PALETTE * Short.BYTES);
        MemorySegment packed = buffers.packed.asSlice(0, (long) sections * MAX_PACKED_LONGS * Long.BYTES);
        handle.packSections(blocks, counts, palettes, packed);

        short[][] sectionPalettes = new short[sections][];
        long[][] words = new long[sections][];
        short[][] raw = new short[sections][];
        for (int s = 0; s < sections; s++) {
            int n = Short.toUnsignedInt(counts.getAtIndex(ValueLayout.JAVA_SHORT, s));
            if (n == 0) {
                raw[s] = blocks.asSlice((long) s * SECTION_BLOCKS * Short.BYTES,
                        (long) SECTION_BLOCKS * Short.BYTES).toArray(ValueLayout.JAVA_SHORT);
                continue;
            }
            sectionPalettes[s] = palettes.asSlice((long) s * MAX_LOCAL_PALETTE * Short.BYTES,
                    (long) n * Short.BYTES).toArray(ValueLayout.JAVA_SHORT);
            words[s] = packed.asSlice((long) s * MAX_PACKED_LONGS * Long.BYTES,
                    (long) packedLongs(n) * Long.BYTES).toArray(ValueLayout.JAVA_LONG);
        }
        // Read the names after generating, not before: the native side names block states as it
        // meets them, so names read first can be short of what the indices above refer to.
        return new GeneratedChunk(names.blocks(handle), sectionPalettes, words, raw,
                names.biomes(handle), biomes.toArray(ValueLayout.JAVA_SHORT), extras);
    }

    /** The reverse of {@link #unpack}. */
    public static GeneratedChunk pack(String[] blockNames, short[] blocks, String[] biomeNames, short[] biomes,
                                      String extras) {
        int sections = blocks.length / SECTION_BLOCKS;
        short[][] palettes = new short[sections][];
        long[][] packed = new long[sections][];
        short[][] raw = new short[sections][];
        int[] entries = new int[blockNames.length]; // One more than the block's place in this section's palette.
        short[] palette = new short[MAX_LOCAL_PALETTE];
        byte[] local = new byte[SECTION_BLOCKS];
        for (int s = 0; s < sections; s++) {
            int base = s * SECTION_BLOCKS;
            int n = 0;
            int previous = -1;
            int entry = 0;
            boolean fits = true;
            for (int i = 0; i < SECTION_BLOCKS; i++) {
                int block = blocks[base + i] & 0xFFFF;
                if (block != previous) {
                    previous = block;
                    entry = entries[block] - 1;
                    if (entry < 0) {
                        if (n == MAX_LOCAL_PALETTE) {
                            fits = false;
                            break;
                        }
                        entry = n++;
                        palette[entry] = (short) block;
                        entries[block] = n;
                    }
                }
                local[i] = (byte) entry;
            }
            for (int i = 0; i < n; i++) {
                entries[palette[i] & 0xFFFF] = 0;
            }
            if (!fits) {
                raw[s] = Arrays.copyOfRange(blocks, base, base + SECTION_BLOCKS);
                continue;
            }
            palettes[s] = Arrays.copyOf(palette, n);
            packed[s] = new long[packedLongs(n)];
            if (n > 1) {
                int bits = bits(n);
                int perLong = 64 / bits;
                for (int i = 0, word = 0; i < SECTION_BLOCKS; word++) {
                    long value = 0;
                    for (int k = 0; k < perLong && i < SECTION_BLOCKS; k++, i++) {
                        value |= (long) (local[i] & 0xFF) << k * bits;
                    }
                    packed[s][word] = value;
                }
            }
        }
        return new GeneratedChunk(blockNames, palettes, packed, raw, biomeNames, biomes, extras);
    }

    /** Longs vanilla's bit storage needs for a block section with an {@code n}-entry palette. */
    public static int packedLongs(int n) {
        if (n == 1) {
            return 0;
        }
        int perLong = 64 / bits(n);
        return (SECTION_BLOCKS + perLong - 1) / perLong;
    }

    private static int bits(int n) {
        return Math.max(4, 32 - Integer.numberOfLeadingZeros(n - 1));
    }

    /** One index into {@link #blockNames} per block, {@code (y * 16 + z) * 16 + x}. */
    public short[] unpack() {
        short[] out = new short[palettes.length * SECTION_BLOCKS];
        for (int s = 0; s < palettes.length; s++) {
            int base = s * SECTION_BLOCKS;
            if (raw[s] != null) {
                System.arraycopy(raw[s], 0, out, base, SECTION_BLOCKS);
            } else if (palettes[s].length == 1) {
                Arrays.fill(out, base, base + SECTION_BLOCKS, palettes[s][0]);
            } else {
                int bits = bits(palettes[s].length);
                int perLong = 64 / bits;
                for (int i = 0; i < SECTION_BLOCKS; i++) {
                    int entry = (int) (packed[s][i / perLong] >>> (i % perLong * bits)) & (1 << bits) - 1;
                    out[base + i] = palettes[s][entry];
                }
            }
        }
        return out;
    }

    /** Whether two chunks are the same however each numbers its names. */
    public boolean sameAs(GeneratedChunk other) {
        return extras.equals(other.extras)
                && same(unpack(), blockNames, other.unpack(), other.blockNames)
                && same(biomes, biomeNames, other.biomes, other.biomeNames);
    }

    private static boolean same(short[] a, String[] aNames, short[] b, String[] bNames) {
        if (a.length != b.length) {
            return false;
        }
        for (int i = 0; i < a.length; i++) {
            if (!aNames[a[i] & 0xFFFF].equals(bNames[b[i] & 0xFFFF])) {
                return false;
            }
        }
        return true;
    }
}
