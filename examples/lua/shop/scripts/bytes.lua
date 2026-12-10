-- Little-endian byte writing for the shop's messages: a writer collects
-- parts, and :done() joins them.
local bytes = {}

local W = {}
W.__index = W

function bytes.writer()
  return setmetatable({ parts = {} }, W)
end

local function put(w, s)
  w.parts[#w.parts + 1] = s
  return w
end

function W:u8(n)
  return put(self, string.char(n % 256))
end

function W:u16(n)
  return put(self, string.char(n % 256, math.floor(n / 256) % 256))
end

function W:u32(n)
  n = n % 4294967296
  return put(self, string.char(n % 256, math.floor(n / 256) % 256,
    math.floor(n / 65536) % 256, math.floor(n / 16777216) % 256))
end

-- A signed 32-bit value, two's complement.
function W:i32(n)
  return self:u32(n < 0 and n + 4294967296 or n)
end

-- str8: a length byte, then the bytes (at most max of them).
function W:str8(s, max)
  s = s:sub(1, max or 255)
  return self:u8(#s):raw(s)
end

function W:raw(s)
  return put(self, s)
end

function W:done()
  return table.concat(self.parts)
end

-- A u16 at byte i of s (1-based), or nil past the end.
function bytes.u16(s, i)
  local a, b = s:byte(i, i + 1)
  if not b then
    return nil
  end
  return a + 256 * b
end

-- A 32-bit checksum of s (FNV-1a), for the catalogue's id.
function bytes.hash(s)
  local h = 2166136261
  for i = 1, #s do
    local b = s:byte(i)
    -- h xor b, on the low byte
    local low = h % 256
    local x = 0
    local bit = 1
    for _ = 1, 8 do
      if (low % 2) ~= (b % 2) then
        x = x + bit
      end
      low, b, bit = math.floor(low / 2), math.floor(b / 2), bit * 2
    end
    h = h - h % 256 + x
    -- times the FNV prime 16777619 = 2^24 + 403, kept below 2^53
    h = (h * 403 + (h % 256) * 16777216) % 4294967296
  end
  return h
end

return bytes
