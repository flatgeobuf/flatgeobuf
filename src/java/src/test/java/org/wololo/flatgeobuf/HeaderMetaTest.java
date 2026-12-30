package org.wololo.flatgeobuf;

import com.google.flatbuffers.FlatBufferBuilder;
import org.junit.Before;
import org.junit.Test;
import org.locationtech.jts.geom.Envelope;
import org.wololo.flatgeobuf.generated.ColumnType;
import org.wololo.flatgeobuf.generated.GeometryType;

import java.io.*;
import java.math.BigInteger;
import java.util.ArrayList;

import static org.junit.Assert.*;

public class HeaderMetaTest {
    HeaderMeta headerMeta = new HeaderMeta();

    @Before
    public void setUp() throws Exception {
        headerMeta.geometryType = GeometryType.Point;
        headerMeta.envelope = new Envelope(0, 1, 0, 1);
        headerMeta.indexNodeSize = 16;
        headerMeta.featuresCount = 16;
        headerMeta.hasZ = true;
        headerMeta.name = "default";
        headerMeta.columns = new ArrayList<>();
    }

    @Test
    public void testWrite() throws IOException {
        File tmpFile = File.createTempFile("tmpFile20221102",".fgb");
        tmpFile.deleteOnExit();
        try (FileOutputStream fileOutputStream = new FileOutputStream(tmpFile)) {
            fileOutputStream.write(Constants.MAGIC_BYTES);
            FlatBufferBuilder bufferBuilder = new FlatBufferBuilder();
            HeaderMeta.write(headerMeta, fileOutputStream, bufferBuilder);
        }
        HeaderMeta result;
        try (FileInputStream inputStream = new FileInputStream(tmpFile)) {
            result = HeaderMeta.read(inputStream);
        }
        assertNotNull(result);
        assertEquals(headerMeta.featuresCount, result.featuresCount);
        assertEquals(headerMeta.indexNodeSize, result.indexNodeSize);
        assertEquals(headerMeta.envelope, result.envelope);
        assertEquals(headerMeta.geometryType, result.geometryType);
        assertEquals(headerMeta.hasZ, result.hasZ);
        tmpFile.deleteOnExit();
    }

    @Test
    public void testColumnBindings() throws IOException {
        Class<?>[] bindings = new Class<?>[ColumnType.names.length];
        bindings[ColumnType.Byte] = Byte.class;
        bindings[ColumnType.UByte] = Integer.class;
        bindings[ColumnType.Bool] = Boolean.class;
        bindings[ColumnType.Short] = Short.class;
        bindings[ColumnType.UShort] = Integer.class;
        bindings[ColumnType.Int] = Integer.class;
        bindings[ColumnType.UInt] = Long.class;
        bindings[ColumnType.Long] = Long.class;
        bindings[ColumnType.ULong] = BigInteger.class;
        bindings[ColumnType.Float] = Float.class;
        bindings[ColumnType.Double] = Double.class;
        bindings[ColumnType.String] = String.class;
        bindings[ColumnType.Json] = String.class;
        bindings[ColumnType.DateTime] = String.class;
        bindings[ColumnType.Binary] = byte[].class;

        for (int type = 0; type < bindings.length; type++) {
            ColumnMeta column = new ColumnMeta();
            column.name = ColumnType.name(type);
            column.type = (byte) type;
            headerMeta.columns.add(column);
        }

        ByteArrayOutputStream out = new ByteArrayOutputStream();
        out.write(Constants.MAGIC_BYTES);
        HeaderMeta.write(headerMeta, out, new FlatBufferBuilder());
        HeaderMeta result = HeaderMeta.read(new ByteArrayInputStream(out.toByteArray()));

        assertEquals(bindings.length, result.columns.size());
        for (int type = 0; type < bindings.length; type++) {
            ColumnMeta column = result.columns.get(type);
            assertEquals(column.name, type, column.type);
            assertEquals(column.name, bindings[type], column.getBinding());
        }
    }
}