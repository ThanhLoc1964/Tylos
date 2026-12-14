param(
    [string]$SourcePath = "D:\Downloads\logo-tylos.png"
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $SourcePath)) {
    throw "Source logo not found: $SourcePath"
}

$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..")
$UiLogoPath = Join-Path $RepoRoot "crates\tylos-ui\assets\tylos-logo.png"
$AppIcoPath = Join-Path $RepoRoot "crates\tylos-app\assets\tylos.ico"

New-Item -ItemType Directory -Path (Split-Path $UiLogoPath -Parent) -Force | Out-Null
New-Item -ItemType Directory -Path (Split-Path $AppIcoPath -Parent) -Force | Out-Null

Add-Type -AssemblyName System.Drawing

$CSharp = @"
using System;
using System.Collections.Generic;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.IO;
using System.Runtime.InteropServices;

public static class TylosLogoOptimizer
{
    public static void BuildAssets(string sourcePath, string uiPngPath, string appIcoPath)
    {
        using (var srcRaw = new Bitmap(sourcePath))
        using (var src = new Bitmap(srcRaw.Width, srcRaw.Height, PixelFormat.Format32bppArgb))
        {
            using (var g = Graphics.FromImage(src))
            {
                g.DrawImage(srcRaw, 0, 0, srcRaw.Width, srcRaw.Height);
            }

            // Crop tightly to the dark squircle region (169..1878 => 1710x1710) and apply
            // a smooth anti-aliased superellipse (n = 5.0) alpha mask to remove all white backdrop/shadow.
            const int cropLeft = 169;
            const int cropTop = 169;
            const int cropSize = 1710;
            const double half = 850.5;
            const double exponent = 5.0;
            const double feather = 2.0;

            using (var cropped = new Bitmap(cropSize, cropSize, PixelFormat.Format32bppArgb))
            {
                var srcRect = new Rectangle(cropLeft, cropTop, cropSize, cropSize);
                var dstRect = new Rectangle(0, 0, cropSize, cropSize);

                BitmapData srcData = src.LockBits(srcRect, ImageLockMode.ReadOnly, PixelFormat.Format32bppArgb);
                BitmapData dstData = cropped.LockBits(dstRect, ImageLockMode.WriteOnly, PixelFormat.Format32bppArgb);

                int srcStride = srcData.Stride;
                int dstStride = dstData.Stride;
                byte[] srcBuf = new byte[srcStride * cropSize];
                byte[] dstBuf = new byte[dstStride * cropSize];
                Marshal.Copy(srcData.Scan0, srcBuf, 0, srcBuf.Length);

                double center = (cropSize - 1) / 2.0;

                for (int y = 0; y < cropSize; y++)
                {
                    double dy = Math.Abs(y - center) / half;
                    double dyPow = Math.Pow(dy, exponent);
                    int srcRow = y * srcStride;
                    int dstRow = y * dstStride;

                    for (int x = 0; x < cropSize; x++)
                    {
                        double dx = Math.Abs(x - center) / half;
                        double norm = Math.Pow(Math.Pow(dx, exponent) + dyPow, 1.0 / exponent);
                        double distFromEdgePx = (1.0 - norm) * half;

                        double alphaFactor;
                        if (distFromEdgePx <= 0.0)
                        {
                            alphaFactor = 0.0;
                        }
                        else if (distFromEdgePx >= feather)
                        {
                            alphaFactor = 1.0;
                        }
                        else
                        {
                            double t = distFromEdgePx / feather;
                            alphaFactor = t * t * (3.0 - 2.0 * t); // smoothstep
                        }

                        int si = srcRow + x * 4;
                        int di = dstRow + x * 4;

                        byte origA = srcBuf[si + 3];
                        byte outA = (byte)Math.Round(origA * alphaFactor);
                        if (outA == 0)
                        {
                            dstBuf[di] = 0;
                            dstBuf[di + 1] = 0;
                            dstBuf[di + 2] = 0;
                            dstBuf[di + 3] = 0;
                        }
                        else
                        {
                            dstBuf[di] = srcBuf[si];
                            dstBuf[di + 1] = srcBuf[si + 1];
                            dstBuf[di + 2] = srcBuf[si + 2];
                            dstBuf[di + 3] = outA;
                        }
                    }
                }

                Marshal.Copy(dstBuf, 0, dstData.Scan0, dstBuf.Length);
                src.UnlockBits(srcData);
                cropped.UnlockBits(dstData);

                using (var stage512 = ResizeBicubic(cropped, 512))
                {
                    using (var png256 = ResizeBicubic(stage512, 256))
                    {
                        png256.Save(uiPngPath, ImageFormat.Png);
                    }

                    int[] icoSizes = new int[] { 16, 24, 32, 48, 64, 256 };
                    var frames = new List<byte[]>();
                    foreach (int sz in icoSizes)
                    {
                        using (var bmp = ResizeBicubic(stage512, sz))
                        using (var ms = new MemoryStream())
                        {
                            bmp.Save(ms, ImageFormat.Png);
                            frames.Add(ms.ToArray());
                        }
                    }

                    using (var fs = new FileStream(appIcoPath, FileMode.Create, FileAccess.Write))
                    using (var bw = new BinaryWriter(fs))
                    {
                        bw.Write((ushort)0); // reserved
                        bw.Write((ushort)1); // ICO type
                        bw.Write((ushort)icoSizes.Length);

                        int offset = 6 + icoSizes.Length * 16;
                        for (int i = 0; i < icoSizes.Length; i++)
                        {
                            int sz = icoSizes[i];
                            byte[] data = frames[i];
                            bw.Write((byte)(sz >= 256 ? 0 : sz));
                            bw.Write((byte)(sz >= 256 ? 0 : sz));
                            bw.Write((byte)0);
                            bw.Write((byte)0);
                            bw.Write((ushort)1);
                            bw.Write((ushort)32);
                            bw.Write((uint)data.Length);
                            bw.Write((uint)offset);
                            offset += data.Length;
                        }

                        foreach (byte[] data in frames)
                        {
                            bw.Write(data);
                        }
                    }
                }
            }
        }
    }

    private static Bitmap ResizeBicubic(Bitmap source, int targetSize)
    {
        var bmp = new Bitmap(targetSize, targetSize, PixelFormat.Format32bppArgb);
        using (var g = Graphics.FromImage(bmp))
        {
            g.Clear(Color.Transparent);
            g.CompositingMode = CompositingMode.SourceOver;
            g.CompositingQuality = CompositingQuality.HighQuality;
            g.InterpolationMode = InterpolationMode.HighQualityBicubic;
            g.SmoothingMode = SmoothingMode.HighQuality;
            g.PixelOffsetMode = PixelOffsetMode.HighQuality;
            g.DrawImage(source, 0, 0, targetSize, targetSize);
        }
        return bmp;
    }
}
"@

Add-Type -TypeDefinition $CSharp -ReferencedAssemblies System.Drawing
[TylosLogoOptimizer]::BuildAssets($SourcePath, $UiLogoPath, $AppIcoPath)

$pngKb = [math]::Round((Get-Item $UiLogoPath).Length / 1KB, 2)
$icoKb = [math]::Round((Get-Item $AppIcoPath).Length / 1KB, 2)
Write-Host "Generated UI PNG: $UiLogoPath ($pngKb KB)" -ForegroundColor Green
Write-Host "Generated App ICO: $AppIcoPath ($icoKb KB)" -ForegroundColor Green
