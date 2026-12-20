import assert from "node:assert/strict";
import {test} from "node:test";
import {pathToFileURL} from "node:url";
import {encOffer} from "./vectors.mjs";
const {decodeQR} = await import(new URL("vendor/qr.js", pathToFileURL(process.env.REMOTE_TEST_SITE + "/")));

// ISO/IEC 18004 v10-L, mask zero: two groups of 68 data codewords and two of 69, each with 18 parity.
function image(payload, damage = false) {
  const size = 57, cells = Array.from({length:size}, () => Array(size).fill(null));
  const set = (x,y,color) => { if (x>=0 && y>=0 && x<size && y<size) cells[y][x] = Number(color); };
  for (const [cx,cy] of [[3,3],[size-4,3],[3,size-4]]) {
    for(let y=-4;y<=4;y++) for(let x=-4;x<=4;x++) {
      const distance = Math.max(Math.abs(x),Math.abs(y));
      set(cx+x,cy+y,distance!==2 && distance!==4);
    }
  }
  for (let i=8;i<size-8;i++) { set(i,6,i%2===0); set(6,i,i%2===0); }
  for (const cx of [6,28,50]) for (const cy of [6,28,50]) {
    if (cx===6 && cy!==28 || cx===50 && cy===6) continue;
    for(let y=-2;y<=2;y++) for(let x=-2;x<=2;x++) set(cx+x,cy+y,Math.max(Math.abs(x),Math.abs(y))!==1);
  }
  const format = 0x77c4, version = 0x0a4d3;
  for (let i=0;i<15;i++) {
    set(i<9?i===8?7:8:14-i,i<6?i:i<8?i+1:8,(format>>i)&1);
    set(i<8?size-1-i:8,i<8?8:size-15+i,(format>>i)&1);
  }
  set(8,size-8,1);
  for(let i=0;i<18;i++) {set(size-11+i%3,Math.floor(i/3),(version>>i)&1); set(Math.floor(i/3),size-11+i%3,(version>>i)&1);}

  const mult = (a,b) => {
    let product = 0;
    while(b) {
      if(b&1) product^=a;
      b>>=1; a<<=1;
      if(a&256) a^=285;
    }
    return product;
  };
  let generator = [1], root = 1;
  for(let i=0;i<18;i++) {
    const next = generator.map((c,j) => mult(c,root) ^ (generator[j-1]??0));
    next.push(1);
    generator = next;
    root = mult(root,2);
  }
  generator.reverse();
  const data = Buffer.alloc(274);
  data[0] = 0x40 | (payload.length >> 12);
  data[1] = (payload.length >> 4) & 255;
  data[2] = (payload.length & 15) << 4;
  for(let i=0;i<payload.length;i++) {
    data[i+2] |= payload.charCodeAt(i) >> 4;
    data[i+3] = (payload.charCodeAt(i) & 15) << 4;
  }
  for(let i=payload.length+3;i<data.length;i++) data[i] = (i-payload.length)%2 ? 236 : 17;
  const groups = [[0,68],[68,136],[136,205],[205,274]].map(([start,end]) => {
    const plain = [...data.subarray(start,end)];
    const remainder = [...plain,...Array(18).fill(0)];
    for(let i=0;i<plain.length;i++) {
      const leading=remainder[i];
      for(let j=0;j<generator.length;j++) remainder[i+j]^=mult(leading,generator[j]);
    }
    return {plain, ecc:remainder.slice(-18)};
  });
  const interleaved = [];
  for(let i=0;i<69;i++) for(const {plain} of groups) if(i<plain.length) interleaved.push(plain[i]);
  for(let i=0;i<18;i++) for(const {ecc} of groups) interleaved.push(ecc[i]);
  if(damage) interleaved[36] ^= 0x89;
  let index=0, up=true;
  for(let col=size-1;col>=1;col-=2,up=!up) {
    if(col===6) col--;
    for(let r=0;r<size;r++) for(const x of [col,col-1]) {
      const y=up?size-1-r:r;
      if(cells[y][x]!==null) continue;
      const bit=(interleaved[index>>3]>>(7-index%8))&1;
      index++;
      set(x,y,bit ^ Number((x+y)%2===0));
    }
  }
  const unit=5, width=(size+8)*unit, dataPixels = new Uint8ClampedArray(width*width*4).fill(255);
  for(let y=0;y<size;y++) for(let x=0;x<size;x++) if(cells[y][x]) {
    for(let j=0;j<unit;j++) for(let i=0;i<unit;i++) {
      const position=(((y+4)*unit+j)*width+(x+4)*unit+i)*4;
      dataPixels.fill(0,position,position+3);
    }
  }
  return {data:dataPixels,width,height:width};
}

test("camera fallback reads a byte-mode offer without BarcodeDetector and corrects a damaged codeword", () => {
  const offer = "https://page.fixture.invalid/#pair=" + encOffer("wss://remote.fixture.invalid/v1/remote/ws").toString("base64url");
  for (const damage of [false,true]) assert.ok(decodeQR(image(offer, damage)) === offer, "QR offer mismatch");
});
