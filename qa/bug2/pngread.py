import sys, zlib, struct

def read_png(path):
    data = open(path, 'rb').read()
    assert data[:8] == b'\x89PNG\r\n\x1a\n'
    pos = 8
    idat = b''
    w = h = bitdepth = ctype = None
    while pos < len(data):
        ln = struct.unpack('>I', data[pos:pos+4])[0]
        typ = data[pos+4:pos+8]
        chunk = data[pos+8:pos+8+ln]
        pos += 12 + ln
        if typ == b'IHDR':
            w, h, bitdepth, ctype, comp, filt, interlace = struct.unpack('>IIBBBBB', chunk)
            assert bitdepth == 8 and interlace == 0, (bitdepth, interlace)
        elif typ == b'IDAT':
            idat += chunk
        elif typ == b'IEND':
            break
    raw = zlib.decompress(idat)
    channels = {0:1, 2:3, 4:2, 6:4}[ctype]
    stride = w * channels
    out = bytearray(w*h*channels)
    prev = bytearray(stride)
    p = 0
    for y in range(h):
        f = raw[p]; p += 1
        line = bytearray(raw[p:p+stride]); p += stride
        if f == 1:
            for i in range(channels, stride):
                line[i] = (line[i] + line[i-channels]) & 255
        elif f == 2:
            for i in range(stride):
                line[i] = (line[i] + prev[i]) & 255
        elif f == 3:
            for i in range(stride):
                a = line[i-channels] if i >= channels else 0
                line[i] = (line[i] + ((a + prev[i]) >> 1)) & 255
        elif f == 4:
            for i in range(stride):
                a = line[i-channels] if i >= channels else 0
                b = prev[i]
                c = prev[i-channels] if i >= channels else 0
                pp = a + b - c
                pa, pb, pc = abs(pp-a), abs(pp-b), abs(pp-c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                line[i] = (line[i] + pr) & 255
        out[y*stride:(y+1)*stride] = line
        prev = line
    return w, h, channels, out

def is_blue(r, g, b):
    return b - r > 40 and b - g > 20

if __name__ == '__main__':
    path = sys.argv[1]
    w, h, ch, buf = read_png(path)
    print('size', w, h, 'channels', ch)
    xs = []; ys = []
    for y in range(h):
        for x in range(w):
            i = (y*w+x)*ch
            r, g, b = buf[i], buf[i+1], buf[i+2]
            if is_blue(r, g, b):
                xs.append(x); ys.append(y)
    if xs:
        print('blue bbox x', min(xs), max(xs), 'y', min(ys), max(ys), 'n', len(xs))
        # blue cell runs on the vertical middle row
        y = (min(ys)+max(ys))//2
        run = []
        for x in range(w):
            i = (y*w+x)*ch
            r, g, b = buf[i], buf[i+1], buf[i+2]
            if is_blue(r, g, b):
                run.append(x)
        print('blue x on row', y, run[:5], '...', run[-5:] if run else '')
    # ink runs (dark text) in the first data row band
    for y in [int(sys.argv[2]) if len(sys.argv) > 2 else 30]:
        cols = []
        for x in range(w):
            i = (y*w+x)*ch
            r, g, b = buf[i], buf[i+1], buf[i+2]
            cols.append('#' if (r < 160 and g < 160 and b < 160) else ('.' if not is_blue(r, g, b) else 'B'))
        print('y', y, ''.join(cols))
