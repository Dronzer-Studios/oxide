package dev.oxide.plugin.vertex;

import dev.oxide.plugin.ffi.OxideNative;
import dev.oxide.plugin.generator.GeneratorService;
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
        return lights.light(kind, sections, air, blocks, states, statesLength, words, wordsLength, light, nibbles);
    }
}
