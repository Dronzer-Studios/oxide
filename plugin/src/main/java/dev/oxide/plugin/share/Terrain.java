package dev.oxide.plugin.share;

import dev.oxide.plugin.generator.GeneratedChunk;

import java.util.Arrays;

/**
 * Packs the blocks and biomes of chunks for the network. Each block is guessed from the ones west,
 * north and below, and a range coder writes how the guess did, which for terrain is mostly next to
 * nothing. Both ends learn from the same chunks, so they must pack and unpack them in one order.
 */
final class Terrain {

    private static final int B = GeneratedChunk.SECTION_BLOCKS;
    private static final int BITS = 16;
    private static final int LITERAL = 16;

    private final short[] same = filled(1 << BITS);
    private final short[] below = filled(1 << BITS);
    private final short[] north = filled(1 << BITS);
    private final short[] guess = filled(1 << BITS);
    private final short[] rows = filled(1 << BITS);
    private final short[] literal = filled(1 << 18);
    /** The last block that followed these neighbours when none of them was it. */
    private final short[] last = new short[1 << BITS];

    private byte[] buffer = new byte[1 << 15];
    private int at;
    private long low;
    private int range;
    private int cache;
    private long pending;
    private int code;

    private static short[] filled(int n) {
        short[] p = new short[n];
        Arrays.fill(p, (short) (1 << 11));
        return p;
    }

    private static int hash(int a, int b, int c) {
        int h = a * 0x9E3779B1 + b * 0x85EBCA6B + c * 0xC2B2AE35;
        return (h ^ h >>> 15) * 0x27D4EB2F >>> 32 - BITS;
    }

    // The range coder is LZMA's: 12-bit probabilities of a 0, carries kept in cache and pending.

    private void put(short[] p, int i, int bit) {
        int prob = p[i];
        int bound = (range >>> 12) * prob;
        if (bit == 0) {
            range = bound;
            p[i] = (short) (prob + (4096 - prob >> 4));
        } else {
            low += bound & 0xFFFFFFFFL;
            range -= bound;
            p[i] = (short) (prob - (prob >> 4));
        }
        while (range >>> 24 == 0) {
            range <<= 8;
            shift();
        }
    }

    private void shift() {
        if (low < 0xFF000000L || low > 0xFFFFFFFFL) {
            int carry = (int) (low >>> 32);
            int next = cache;
            do {
                if (at == buffer.length) {
                    buffer = Arrays.copyOf(buffer, at * 2);
                }
                buffer[at++] = (byte) (next + carry);
                next = 0xFF;
            } while (--pending != 0);
            cache = (int) (low >>> 24) & 0xFF;
        }
        pending++;
        low = (low & 0x00FFFFFFL) << 8;
    }

    private int get(short[] p, int i) {
        int prob = p[i];
        int bound = (range >>> 12) * prob;
        int bit;
        if (Integer.compareUnsigned(code, bound) < 0) {
            range = bound;
            p[i] = (short) (prob + (4096 - prob >> 4));
            bit = 0;
        } else {
            code -= bound;
            range -= bound;
            p[i] = (short) (prob - (prob >> 4));
            bit = 1;
        }
        while (range >>> 24 == 0) {
            range <<= 8;
            code = code << 8 | next();
        }
        return bit;
    }

    private int next() {
        return at < buffer.length ? buffer[at++] & 0xFF : 0;
    }

    private void putLiteral(int value, int tree) {
        int node = 1;
        for (int i = LITERAL - 1; i >= 0; i--) {
            int bit = value >>> i & 1;
            put(literal, tree << 17 | (node & 0x1FFFF), bit);
            node = node << 1 | bit;
        }
    }

    private int getLiteral(int tree) {
        int node = 1;
        for (int i = 0; i < LITERAL; i++) {
            node = node << 1 | get(literal, tree << 17 | (node & 0x1FFFF));
        }
        return node & 0xFFFF;
    }

    /** {@code width} by {@code width} layers, one above the other. */
    byte[] pack(short[] blocks, short[] biomes) {
        at = 0;
        low = 0;
        range = -1;
        cache = 0;
        pending = 1;
        code(blocks, 16, 0, true);
        code(biomes, 4, 1, true);
        for (int i = 0; i < 5; i++) {
            shift();
        }
        return Arrays.copyOfRange(buffer, 1, at);
    }

    void unpack(byte[] packed, short[] blocks, short[] biomes) {
        buffer = packed;
        at = 0;
        range = -1;
        code = 0;
        for (int i = 0; i < 4; i++) {
            code = code << 8 | next();
        }
        code(blocks, 16, 0, false);
        code(biomes, 4, 1, false);
        buffer = new byte[1 << 15];
    }

    private void code(short[] a, int width, int tree, boolean write) {
        int layer = width * width;
        int before = 0;
        int salt = tree * 7919;
        for (int row = 0; row < a.length; row += width) {
            boolean under = row >= layer;
            // Whether the whole row is the one below it.
            if (under) {
                int first = a[row - layer] & 0xFFFF;
                int end = a[row - layer + width - 1] & 0xFFFF;
                int k = hash(first + salt, end, before & 0x1FF);
                int bit;
                if (write) {
                    bit = Arrays.equals(a, row, row + width, a, row - layer, row - layer + width) ? 0 : 1;
                    put(rows, k, bit);
                } else {
                    bit = get(rows, k);
                }
                before = before << 1 | bit;
                if (bit == 0) {
                    if (!write) {
                        System.arraycopy(a, row - layer, a, row, width);
                    }
                    continue;
                }
            }
            boolean behind = row % layer != 0;
            for (int i = row; i < row + width; i++) {
                int b = under ? a[i - layer] & 0xFFFF : 0xFFFF;
                int n = behind ? a[i - width] & 0xFFFF : b;
                int w = i > row ? a[i - 1] & 0xFFFF : n;
                int nw = behind && i > row ? a[i - width - 1] & 0xFFFF : n;
                int nb = under && behind ? a[i - layer - width] & 0xFFFF : b;
                int wb = under && i > row ? a[i - layer - 1] & 0xFFFF : b;
                int k = hash(w + salt, b, n) ^ (nw == w ? 1 : 0) ^ (nb == n ? 2 : 0) ^ (wb == w ? 4 : 0);
                int v = a[i] & 0xFFFF;
                if (bit(same, k, v == w, write)) {
                    v = w;
                } else if (b != w && bit(below, k, v == b, write)) {
                    v = b;
                } else if (n != w && n != b && bit(north, k, v == n, write)) {
                    v = n;
                } else {
                    int g = last[k] & 0xFFFF;
                    if (bit(guess, k, v == g, write)) {
                        v = g;
                    } else {
                        if (write) {
                            putLiteral(v, tree);
                        } else {
                            v = getLiteral(tree);
                        }
                        last[k] = (short) v;
                    }
                }
                a[i] = (short) v;
            }
        }
    }

    private boolean bit(short[] p, int k, boolean yes, boolean write) {
        if (write) {
            put(p, k, yes ? 0 : 1);
            return yes;
        }
        return get(p, k) == 0;
    }
}
