package org.wololo.flatgeobuf;

import com.google.flatbuffers.FlatBufferBuilder;
import org.junit.Before;
import org.junit.Test;
import org.locationtech.jts.geom.Envelope;
import org.wololo.flatgeobuf.generated.ColumnType;
import org.wololo.flatgeobuf.generated.GeometryType;

import java.io.*;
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
    public void testFloatColumn() throws IOException {
        ColumnMeta column = new ColumnMeta();
        column.name = "height";
        column.type = ColumnType.Float;
        headerMeta.columns.add(column);

        ByteArrayOutputStream out = new ByteArrayOutputStream();
        out.write(Constants.MAGIC_BYTES);
        HeaderMeta.write(headerMeta, out, new FlatBufferBuilder());
        HeaderMeta result = HeaderMeta.read(new ByteArrayInputStream(out.toByteArray()));

        assertEquals(1, result.columns.size());
        assertEquals(ColumnType.Float, result.columns.get(0).type);
        assertEquals(Float.class, result.columns.get(0).getBinding());
    }
}