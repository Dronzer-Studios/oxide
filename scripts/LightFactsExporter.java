// Exports what every block state of the REAL Minecraft 26.2 does to light: how much it emits, how
// much it dampens, and which part of each face stops light (slabs, stairs, farmland...). Read out
// of the game itself, never written from memory. Run it exactly like BlockFactsExporter.java:
//
//   java -cp "$MC:$LIBS" scripts/LightFactsExporter.java > reference/light_facts.tsv
//
// Output: "mask\t<id>\t<64 hex digits>" lines (a 16x16 face, bit u*16+v, u and v being the two axes
// other than the face's, in x, y, z order), then "<state>\t<emission>\t<dampening>\t<faces>" lines.
// <faces> is "-" when shape plays no part, otherwise six mask ids: down up north south west east.
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.TreeMap;
import net.minecraft.SharedConstants;
import net.minecraft.core.Direction;
import net.minecraft.core.registries.BuiltInRegistries;
import net.minecraft.server.Bootstrap;
import net.minecraft.world.level.block.Block;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.level.block.state.properties.Property;
import net.minecraft.world.phys.shapes.VoxelShape;

public class LightFactsExporter {
    static final Map<String, Integer> MASKS = new LinkedHashMap<>();

    public static void main(String[] args) {
        SharedConstants.tryDetectVersion();
        Bootstrap.bootStrap();
        MASKS.put("0".repeat(64), 0);
        MASKS.put("f".repeat(64), 1);
        StringBuilder out = new StringBuilder();
        for (Block block : BuiltInRegistries.BLOCK) {
            for (BlockState state : block.getStateDefinition().getPossibleStates()) {
                out.append(BuiltInRegistries.BLOCK.getKey(block));
                TreeMap<String, String> properties = new TreeMap<>();
                for (Property<?> property : state.getProperties()) {
                    properties.put(property.getName(), name(property, state));
                }
                if (!properties.isEmpty()) {
                    out.append(properties.toString().replace('{', '[').replace('}', ']').replace(", ", ","));
                }
                out.append('\t').append(state.getLightEmission()).append('\t').append(state.getLightDampening()).append('\t');
                if (state.canOcclude() && state.useShapeForLightOcclusion()) {
                    for (Direction face : Direction.values()) {
                        if (face.ordinal() > 0) out.append(' ');
                        out.append(mask(state.getFaceOcclusionShape(face), face, state));
                    }
                } else {
                    out.append('-');
                }
                out.append('\n');
            }
        }
        StringBuilder head = new StringBuilder();
        MASKS.forEach((bits, id) -> head.append("mask\t").append(id).append('\t').append(bits).append('\n'));
        System.out.print(head.append(out));
    }

    private static int mask(VoxelShape shape, Direction face, BlockState state) {
        long[] bits = new long[4];
        shape.forAllBoxes((x0, y0, z0, x1, y1, z1) -> {
            double[] lo = {x0, y0, z0}, hi = {x1, y1, z1};
            int axis = face.getAxis().ordinal();
            int ua = axis == 0 ? 1 : 0, va = axis == 2 ? 1 : 2;
            for (double c : new double[] {lo[ua], lo[va], hi[ua], hi[va]}) {
                if (Math.abs(c * 16 - Math.rint(c * 16)) > 1e-6) {
                    throw new IllegalStateException(state + " " + face + ": not on the 1/16 grid: " + c);
                }
            }
            for (int u = (int) Math.rint(lo[ua] * 16); u < Math.rint(hi[ua] * 16); u++) {
                for (int v = (int) Math.rint(lo[va] * 16); v < Math.rint(hi[va] * 16); v++) {
                    bits[(u * 16 + v) >> 6] |= 1L << ((u * 16 + v) & 63);
                }
            }
        });
        String key = String.format("%016x%016x%016x%016x", bits[0], bits[1], bits[2], bits[3]);
        return MASKS.computeIfAbsent(key, k -> MASKS.size());
    }

    private static <T extends Comparable<T>> String name(Property<T> property, BlockState state) {
        return property.getName(state.getValue(property));
    }
}
