package org.wololo.flatgeobuf;

import org.wololo.flatgeobuf.generated.ColumnType;

import java.math.BigInteger;

public class ColumnMeta {
    public String name;
    public byte type;
    public String title;
    public String description;
    public int width;
    public int precision;
    public int scale;
    public boolean nullable;
    public boolean unique;
    public boolean primary_key;
    public String metadata;

    /**
     * The Java class for values of this column. Java has no unsigned types, so
     * unsigned columns use a class that can hold their full range.
     */
    public Class<?> getBinding() {
        switch (type) {
        case ColumnType.Bool:
            return Boolean.class;
        case ColumnType.Byte:
            return Byte.class;
        case ColumnType.UByte:
            return Integer.class;
        case ColumnType.Short:
            return Short.class;
        case ColumnType.UShort:
            return Integer.class;
        case ColumnType.Int:
            return Integer.class;
        case ColumnType.UInt:
            return Long.class;
        case ColumnType.Long:
            return Long.class;
        case ColumnType.ULong:
            return BigInteger.class;
        case ColumnType.Float:
            return Float.class;
        case ColumnType.Double:
            return Double.class;
        case ColumnType.String:
            return String.class;
        case ColumnType.Json:
            return String.class;
        case ColumnType.DateTime:
            return String.class;
        case ColumnType.Binary:
            return byte[].class;
        default:
            throw new RuntimeException("Unknown type");
        }
    }
}