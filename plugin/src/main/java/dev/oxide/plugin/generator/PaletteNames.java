package dev.oxide.plugin.generator;

import dev.oxide.plugin.ffi.OxideNative;

import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.function.IntFunction;

/**
 * Palette names per handle. The native palettes only grow and an index never changes meaning, so
 * only names past the known length are read across the FFI boundary.
 */
public final class PaletteNames {

    private final Map<OxideNative.Handle, String[]> blocks = new ConcurrentHashMap<>();
    private final Map<OxideNative.Handle, String[]> biomes = new ConcurrentHashMap<>();

    String[] blocks(OxideNative.Handle handle) {
        return names(blocks, handle, handle.blockPaletteSize(), handle::blockPaletteName);
    }

    String[] biomes(OxideNative.Handle handle) {
        return names(biomes, handle, handle.biomePaletteSize(), handle::biomePaletteName);
    }

    private static String[] names(Map<OxideNative.Handle, String[]> cache, OxideNative.Handle handle,
                                  int size, IntFunction<String> read) {
        String[] cached = cache.get(handle);
        int known = cached == null ? 0 : cached.length;
        if (known >= size && cached != null) {
            return cached;
        }
        String[] names = new String[size];
        for (int i = 0; i < size; i++) {
            names[i] = i < known ? cached[i] : read.apply(i);
        }
        // Another thread may have grown it further meanwhile; keep whichever is longer.
        return cache.merge(handle, names, (a, b) -> a.length >= b.length ? a : b);
    }
}
