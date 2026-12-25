"""Independent, read-only PCWAL001 verifier for local acceptance fixtures."""
import hashlib
import struct


def fields(data):
    offset = 0
    def number():
        nonlocal offset
        value = 0
        for shift in range(0,70,7):
            byte = data[offset]
            offset += 1
            value |= (byte & 127) << shift
            if byte < 128:
                return value
        raise ValueError("oversized protobuf varint")
    values = {}
    while offset < len(data):
        tag = number()
        if tag & 7 == 0:
            value = number()
        elif tag & 7 == 2:
            size = number()
            value = data[offset:offset+size]
            if len(value)!=size:
                raise ValueError("short protobuf field")
            offset += size
        else:
            raise ValueError("unexpected wire type")
        values[tag>>3] = value
    return values


class Journal:
    def __init__(self, path):
        self.entries = {}
        self.applied = None
        pending = []
        previous = bytes(32)
        self.stable = 0
        with path.open("rb") as stream:
            stream.seek(0,2)
            end = stream.tell()
            stream.seek(0)
            while end-stream.tell() >= 17:
                offset = stream.tell()
                header = stream.read(17)
                magic,kind,size,inv = struct.unpack(">8sBII",header)
                assert magic==b"PCWAL001" and kind in (1,2) and size^inv==0xffffffff and size<=2*1024*1024
                if stream.tell()+size+32>end:
                    break
                data=stream.read(size)
                previous=hashlib.sha256(previous+offset.to_bytes(8,"big")+header+data).digest()
                assert stream.read(32)==previous, "WAL checksum mismatch"
                value=fields(data)
                if kind==1:
                    pending.append((value[3], data))
                    continue
                self.anchor=fields(value[4])
                self.floor=fields(self.anchor.get(2,b"")).get(2,0)
                self.applied=value.get(5,0)
                if pending:
                    first=pending[0][0]
                    if self.entries and first<=next(reversed(self.entries)):
                        self.entries={i:b for i,b in self.entries.items() if i<first}
                    for i,b in pending:
                        assert i==self.floor+len(self.entries)+1
                        self.entries[i]=b
                    pending.clear()
                assert self.floor<=self.applied<=value.get(8,0)==self.floor+len(self.entries)
                self.stable=stream.tell()
        assert self.applied is not None, "no complete WAL state"

    def applied_rows(self):
        return ((i,data) for i,data in self.entries.items() if i<=self.applied)
