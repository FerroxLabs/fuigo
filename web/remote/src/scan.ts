type Detector = {detect: (input: HTMLVideoElement) => Promise<{rawValue: string}[]>};
type DetectorFactory = new (options: {formats: string[]}) => Detector;

export async function scan(video: HTMLVideoElement, signal: AbortSignal) {
  const stream = await navigator.mediaDevices.getUserMedia({video: {facingMode: "environment"}});
  try {
    if (signal.aborted) return;
    video.srcObject = stream;
    await video.play();
    const Detector = (globalThis as typeof globalThis & {BarcodeDetector?: DetectorFactory}).BarcodeDetector;
    let detector: Detector | undefined;
    try { if (Detector) detector = new Detector({formats: ["qr_code"]}); } catch { /* Use the QR decoder. */ }
    const {decodeQR} = await import("../vendor/qr.js");
    const canvas = document.createElement("canvas");
    const ctx = canvas.getContext("2d", {willReadFrequently: true});
    while (!signal.aborted) {
      if (detector) {
        try {
          const code = (await detector.detect(video))[0];
          if (code) return code.rawValue;
        } catch { detector = undefined; }
      } else if (ctx && video.videoWidth) {
        canvas.width = Math.min(960, video.videoWidth);
        canvas.height = Math.round(video.videoHeight * canvas.width / video.videoWidth);
        ctx.drawImage(video, 0, 0, canvas.width, canvas.height);
        const code = decodeQR(ctx.getImageData(0, 0, canvas.width, canvas.height));
        if (code) return code;
      }
      await new Promise(resolve => setTimeout(resolve, 175));
    }
  } finally {
    stream.getTracks().forEach(track => track.stop());
    video.srcObject = null;
  }
}
