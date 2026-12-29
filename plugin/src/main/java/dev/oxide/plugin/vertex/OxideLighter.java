package dev.oxide.plugin.vertex;

import dev.oxide.plugin.ffi.OxideNative;
import dev.oxide.plugin.generator.GeneratorService;
import dev.oxide.plugin.watch.Activity;
import dev.vertex.engine.api.ChunkLighter;

import java.lang.foreign.MemorySegment;

/** Lights new chunks with the {@code oxide-light} engine. */
final class OxideLighter implements ChunkLighter {

    private final GeneratorService service;
    private OxideNative.Lights lights;

    OxideLighter(GeneratorService service) {
        this.service = service;
    }

    @Override
    public boolean prepare(MemorySegment states, int stateCount, MemorySegment masks, int maskCount) {
        lights = service.nativeLibrary().lights(states, stateCount, masks, maskCount);
        return true;
    }

    @Override
    public boolean light(int kind, int sections, int air, MemorySegment blocks, MemorySegment states, long statesLength,
                         MemorySegment words, long wordsLength, MemorySegment light, MemorySegment nibbles) {
        long began = System.nanoTime();
        boolean done = lights.light(kind, sections, air, blocks, states, statesLength, words, wordsLength, light, nibbles);
        // The light engine does not say which chunk this is.
        Activity.call(!done ? Activity.Call.LIGHT_DECLINED : kind == KIND_SKY ? Activity.Call.LIGHT_SKY : Activity.Call.LIGHT_BLOCK,
                began, "", 0, 0);
        return done;
    }
}
