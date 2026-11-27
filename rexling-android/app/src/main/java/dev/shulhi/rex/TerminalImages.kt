package dev.shulhi.rex

import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Rect
import android.graphics.RectF
import java.nio.ByteBuffer

/** Called by the IO packet decoder; never convert pixels or allocate bitmaps in View.onDraw. */
internal fun decodeTerminalImage(id: Long,generation: Long,w: Int,h: Int,data: ByteBuffer): TerminalImage {
    // Native ARGB_8888 memory is premultiplied RGBA on Android, so pixels in that form
    // need no swizzle or temporary IntArray. Opaque pixels already are.
    val start=data.position();val end=start+w*h*4
    val bitmap=Bitmap.createBitmap(w,h,Bitmap.Config.ARGB_8888)
    if(bitmap.rowBytes==w*4) {
        // A frame of video or of a web page is millions of pixels. An off-heap packet is scanned
        // natively, and premultiplied there if any pixel is see-through; a heap one is scanned in place.
        // Writing is safe because each packet's pixels are decoded once and the buffer is refilled per update.
        val ready=if(data.isDirect) {
            if(data.isReadOnly) -1 else NativeBridge.premultiplyPixels(data,start,end-start)
        } else if(data.hasArray()) {
            val rgba=data.array();val last=data.arrayOffset()+end
            var alpha=data.arrayOffset()+start+3
            while(alpha<last && rgba[alpha]==(-1).toByte()) alpha+=4
            if(alpha>=last) 1 else -1
        } else -1
        if(ready>=0) {
            val pixels=data.duplicate();pixels.limit(end)
            bitmap.copyPixelsFromBuffer(pixels)
            bitmap.setHasAlpha(ready==0)
            return TerminalImage(id,generation,w,h,bitmap)
        }
    }
    bitmap.recycle()
    val pixels=IntArray(w*h)
    for(i in pixels.indices) {
        val p=start+i*4
        pixels[i]=((data.get(p+3).toInt() and 255) shl 24) or ((data.get(p).toInt() and 255) shl 16) or
            ((data.get(p+1).toInt() and 255) shl 8) or (data.get(p+2).toInt() and 255)
    }
    return TerminalImage(id,generation,w,h,Bitmap.createBitmap(pixels,w,h,Bitmap.Config.ARGB_8888))
}

internal class TerminalImages {
    private val paint=Paint(Paint.ANTI_ALIAS_FLAG or Paint.FILTER_BITMAP_FLAG)
    fun draw(canvas: Canvas,screen: TerminalScreen,layer: Int,left: Float,top: Float,right: Float,bottom: Float,cw: Float,ch: Float) {
        val sx=cw/screen.imageCellWidth.coerceAtLeast(1);val sy=ch/screen.imageCellHeight.coerceAtLeast(1)
        val save=canvas.save();canvas.clipRect(left,top,right,bottom)
        for(p in screen.images) {
            if(p.layer!=layer) continue
            val x=left+p.col*cw+p.offsetX*sx;val y=top+p.row*ch+p.offsetY*sy
            val target=RectF(x,y,x+p.width*sx,y+p.height*sy)
            if(!RectF.intersects(target,RectF(left,top,right,bottom))) continue
            canvas.drawBitmap(checkNotNull(p.image.bitmap),Rect(p.sourceX,p.sourceY,p.sourceX+p.sourceWidth,p.sourceY+p.sourceHeight),target,paint)
        }
        canvas.restoreToCount(save)
    }
}
