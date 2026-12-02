package dev.shulhi.rex

import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Rect
import android.graphics.RectF
import java.nio.ByteBuffer
import java.util.ArrayDeque
import kotlin.math.abs
import kotlin.math.round

/**
 * Tear-free bounded reuse pool for decoded Kitty image surfaces.
 * Retired surfaces wait in quarantine until both the replacing revision has been drawn on the UI
 * thread and two subsequent onFrameDrawn calls have completed (or the image was never drawn), so
 * hardware RenderThread never reads a bitmap whose pixels are being overwritten.
 */
internal class BitmapPool<T>(
    private val maxBytes: Long = 32L * 1024 * 1024,
    private val byteSize: (T) -> Long,
    private val isReusable: (T) -> Boolean = { true },
) {
    private data class Retired<T>(
        val surface: T,
        val width: Int,
        val height: Int,
        val bytes: Long,
        val image: TerminalImage,
        val replacedByRev: Long,
        var drawsAfterReplace: Int = 0,
    )

    private val lock = Any()
    private val quarantine = ArrayDeque<Retired<T>>()
    private val ready = LinkedHashMap<Pair<Int, Int>, ArrayDeque<T>>()
    private var totalBytes = 0L
    private var lastDrawnRevision = 0L

    fun onFrameDrawn(revision: Long) {
        synchronized(lock) {
            if (revision > lastDrawnRevision) lastDrawnRevision = revision
            promoteLocked(frameCompleted = true)
        }
    }

    fun acquire(width: Int, height: Int): T? = synchronized(lock) {
        promoteLocked(frameCompleted = false)
        val key = width to height
        val bucket = ready[key] ?: return@synchronized null
        while (!bucket.isEmpty()) {
            val candidate = bucket.removeFirst()
            totalBytes -= byteSize(candidate)
            if (bucket.isEmpty()) ready.remove(key)
            if (isReusable(candidate)) return@synchronized candidate
        }
        null
    }

    fun retire(image: TerminalImage, surface: T, replacedByRev: Long) {
        val bytes = byteSize(surface)
        if (bytes <= 0L || bytes > maxBytes || image.isPinned || !isReusable(surface)) return
        synchronized(lock) {
            quarantine.addLast(Retired(surface, image.width, image.height, bytes, image, replacedByRev))
            totalBytes += bytes
            promoteLocked(frameCompleted = false)
            trimToBudgetLocked()
        }
    }

    fun clear() {
        synchronized(lock) {
            ready.clear()
            quarantine.clear()
            totalBytes = 0L
        }
    }

    private fun promoteLocked(frameCompleted: Boolean) {
        if (quarantine.isEmpty()) return
        val it = quarantine.iterator()
        while (it.hasNext()) {
            val entry = it.next()
            if (entry.image.isPinned || !isReusable(entry.surface)) {
                it.remove()
                totalBytes -= entry.bytes
                continue
            }
            if (lastDrawnRevision >= entry.replacedByRev) {
                if (!entry.image.wasDrawn) {
                    it.remove()
                    ready.getOrPut(entry.width to entry.height) { ArrayDeque() }.addLast(entry.surface)
                } else if (frameCompleted) {
                    entry.drawsAfterReplace++
                    if (entry.drawsAfterReplace >= 2) {
                        it.remove()
                        ready.getOrPut(entry.width to entry.height) { ArrayDeque() }.addLast(entry.surface)
                    }
                }
            }
        }
    }

    private fun trimToBudgetLocked() {
        while (totalBytes > maxBytes) {
            val it = ready.entries.iterator()
            if (it.hasNext()) {
                val bucket = it.next().value
                val dropped = bucket.removeFirst()
                totalBytes -= byteSize(dropped)
                if (bucket.isEmpty()) it.remove()
                continue
            }
            val oldest = quarantine.pollFirst() ?: break
            totalBytes -= oldest.bytes
        }
    }
}

internal fun createAndroidBitmapPool(): BitmapPool<Bitmap> = BitmapPool(
    byteSize = { bitmap -> bitmap.allocationByteCount.toLong().coerceAtLeast(bitmap.width.toLong() * bitmap.height * 4L) },
    isReusable = { bitmap -> !bitmap.isRecycled && bitmap.isMutable && bitmap.config == Bitmap.Config.ARGB_8888 },
)

/** Called by the IO packet decoder; never convert pixels or allocate bitmaps in View.onDraw. */
internal fun decodeTerminalImage(
    id: Long,
    generation: Long,
    w: Int,
    h: Int,
    data: ByteBuffer,
    opaque: Boolean? = null,
    bitmapPool: BitmapPool<Bitmap>? = null,
): TerminalImage {
    // Native ARGB_8888 memory is premultiplied RGBA on Android, so pixels in that form
    // need no swizzle or temporary IntArray. Opaque pixels already are.
    val start=data.position();val end=start+w*h*4
    val pooled=bitmapPool?.acquire(w,h)
    val bitmap=pooled ?: Bitmap.createBitmap(w,h,Bitmap.Config.ARGB_8888)
    if(bitmap.rowBytes==w*4) {
        // Known-opaque RXT9 assets skip alpha scanning and JNI calls; known-translucent heap buffers skip
        // scanning for all-255 alpha and fall directly to pixel conversion.
        val ready=when {
            opaque==true -> 1
            data.isDirect -> if(data.isReadOnly) -1 else NativeBridge.premultiplyPixels(data,start,end-start)
            data.hasArray() && opaque!=false -> {
                val rgba=data.array();val last=data.arrayOffset()+end
                var alpha=data.arrayOffset()+start+3
                while(alpha<last && rgba[alpha]==(-1).toByte()) alpha+=4
                if(alpha>=last) 1 else -1
            }
            else -> -1
        }
        if(ready>=0) {
            val pixels=data.duplicate();pixels.limit(end)
            bitmap.copyPixelsFromBuffer(pixels)
            bitmap.setHasAlpha(ready==0)
            return TerminalImage(id,generation,w,h,bitmap)
        }
    }
    if(pooled==null) bitmap.recycle()
    val pixels=IntArray(w*h)
    for(i in pixels.indices) {
        val p=start+i*4
        pixels[i]=((data.get(p+3).toInt() and 255) shl 24) or ((data.get(p).toInt() and 255) shl 16) or
            ((data.get(p+1).toInt() and 255) shl 8) or (data.get(p+2).toInt() and 255)
    }
    if(pooled!=null) {
        pooled.setHasAlpha(opaque!=true)
        pooled.setPixels(pixels,0,w,0,0,w,h)
        return TerminalImage(id,generation,w,h,pooled)
    }
    return TerminalImage(id,generation,w,h,Bitmap.createBitmap(pixels,w,h,Bitmap.Config.ARGB_8888))
}

internal class TerminalImages {
    private val filteredPaint=Paint(Paint.ANTI_ALIAS_FLAG or Paint.FILTER_BITMAP_FLAG)
    private val exactPaint=Paint()
    private val srcRect=Rect()
    private val dstRect=RectF()
    private val clipRect=RectF()
    fun draw(canvas: Canvas,screen: TerminalScreen,layer: Int,left: Float,top: Float,right: Float,bottom: Float,cw: Float,ch: Float) {
        val sx=cw/screen.imageCellWidth.coerceAtLeast(1);val sy=ch/screen.imageCellHeight.coerceAtLeast(1)
        clipRect.set(left,top,right,bottom)
        val save=canvas.save();canvas.clipRect(clipRect)
        for(p in screen.images) {
            if(p.layer!=layer) continue
            val x=left+p.col*cw+p.offsetX*sx;val y=top+p.row*ch+p.offsetY*sy
            val dw=p.width*sx;val dh=p.height*sy
            dstRect.set(x,y,x+dw,y+dh)
            if(!RectF.intersects(dstRect,clipRect)) continue
            srcRect.set(p.sourceX,p.sourceY,p.sourceX+p.sourceWidth,p.sourceY+p.sourceHeight)
            val exact=abs(dw-p.sourceWidth)<0.01f && abs(dh-p.sourceHeight)<0.01f &&
                abs(x-round(x))<0.01f && abs(y-round(y))<0.01f
            p.image.wasDrawn=true
            canvas.drawBitmap(checkNotNull(p.image.bitmap),srcRect,dstRect,if(exact) exactPaint else filteredPaint)
        }
        canvas.restoreToCount(save)
    }
}
