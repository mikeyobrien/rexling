package dev.shulhi.rex

import android.graphics.Bitmap
import java.nio.ByteBuffer
import java.nio.ByteOrder

internal sealed interface TerminalUpdate {
    data class Full(val state: AppState): TerminalUpdate
    data class ScreenOnly(val revision: Long, val screen: TerminalScreen): TerminalUpdate
    data class PaneFrames(val frames: Map<String,TerminalScreen>): TerminalUpdate
}

private data class UnderlineRange(val start: Int, val end: Int, val style: Int, val color: Int)

/** State is decoder-local: row deltas never cross a connection or an unknown base. */
internal class TerminalUpdates(
    private val imageDecoder: (Long,Long,Int,Int,ByteBuffer,Boolean?)->TerminalImage,
    private val bitmapPool: BitmapPool<Bitmap>? = null,
) {
    constructor(bitmapPool: BitmapPool<Bitmap>? = null) : this(
        { id, g, w, h, data, opaque -> decodeTerminalImage(id, g, w, h, data, opaque, bitmapPool) },
        bitmapPool,
    )
    constructor(imageDecoder: (Long,Long,Int,Int,ByteBuffer)->TerminalImage) : this(
        { id, g, w, h, data, _ -> imageDecoder(id, g, w, h, data) },
        null,
    )
    var revision: Long=0;private set
    private var state=AppState()
    private val paneFrames=LinkedHashMap<String,TerminalScreen>()
    /** Materialize the full snapshot for consumers that inspect individual packets. */
    fun decode(bytes: ByteArray): AppState = decode(ByteBuffer.wrap(bytes))
    /** Decodes from the buffer's position to its limit. Nothing keeps a reference to the buffer afterwards. */
    fun decode(packet: ByteBuffer): AppState = when(val update=decodeUpdate(packet)) {
        is TerminalUpdate.Full -> update.state
        is TerminalUpdate.ScreenOnly -> state
        is TerminalUpdate.PaneFrames -> state.copy(revision=revision,previewFrames=update.frames)
    }

    fun decodeUpdate(bytes: ByteArray): TerminalUpdate = decodeUpdate(ByteBuffer.wrap(bytes))
    /** Decodes from the buffer's position to its limit. Nothing keeps a reference to the buffer afterwards. */
    fun decodeUpdate(packet: ByteBuffer): TerminalUpdate {
        require(packet.remaining() in 17..134217728) {"Invalid terminal packet size"}
        val data=packet.order(ByteOrder.LITTLE_ENDIAN)
        val version=data.int
        require(version in listOf(0x31545852,0x32545852,0x33545852,0x34545852,0x35545852,0x36545852,0x37545852,0x38545852,0x39545852)) {"Unsupported terminal packet"}
        val nextRevision=data.long;require(nextRevision>revision)
        fun text(): String {val n=data.int;require(n>=0 && n<=data.remaining());val raw=ByteArray(n);data.get(raw);return raw.toString(Charsets.UTF_8)}
        val metadata=text()
        fun readFrame(previous: TerminalScreen?): TerminalScreen? = when(val flag=data.get().toInt()) {
            0->previous
            1->null
            2,3->{
                val columns=data.short.toInt() and 0xffff;val rows=data.short.toInt() and 0xffff
                require(columns>0 && rows>0 && columns.toLong()*rows<=2_000_000)
                val x=data.int;val y=data.int;val fg=data.int;val bg=data.int
                val scroll=TerminalScroll(data.long,data.long,data.long)
                val inputFlags=if(version>=0x32545852) data.get().toInt() and 0xff else 0
                val cursorFlags=if(version>=0x36545852) data.get().toInt() and 0xff else 1
                require(cursorFlags in 0..7) {"Invalid cursor flags"}
                if(flag==2) require(previous!=null && previous.columns==columns && previous.rows==rows) {"Missing terminal delta base"}
                // RXT5: rows moved by `shift` (positive: up) before changed rows apply.
                val shift=if(version>=0x35545852) data.short.toInt() else 0
                require(shift==0 || (flag==2 && kotlin.math.abs(shift)<rows)) {"Invalid terminal row shift"}
                fun readRow(row: Int): List<TerminalCell> {
                    val count=data.short.toInt() and 0xffff;require(count<=columns)
                    val cells=List(count) {
                        val col=data.short.toInt() and 0xffff;val width=data.get().toInt() and 0xff
                        val attrs=data.int;val foreground=data.int;val background=data.int
                        require(col<columns && width<=2)
                        TerminalCell(col,row,text(),foreground,background,attrs,width)
                    }
                    val linked=if(version>=0x33545852) {
                        val n=data.short.toInt() and 0xffff;require(n<=columns)
                        var end=0
                        val links=List(n) {
                            val start=data.short.toInt() and 0xffff;val stop=data.short.toInt() and 0xffff
                            require(start>=end && stop>start && stop<=columns);end=stop
                            val uri=text();require(uri.isNotEmpty() && uri.toByteArray(Charsets.UTF_8).size<=65536)
                            Triple(start,stop,uri)
                        }
                        if(links.isEmpty()) cells else {
                            var index=0
                            cells.map {cell->
                                while(index<links.size && links[index].second<=cell.x) index++
                                val link=links.getOrNull(index)
                                if(link!=null && cell.x>=link.first && cell.x<link.second) cell.copy(hyperlink=link.third) else cell
                            }
                        }
                    } else cells
                    return if(version>=0x39545852) {
                        val uCount=data.short.toInt() and 0xffff;require(uCount<=columns)
                        var uEnd=0
                        val ranges=List(uCount) {
                            val start=data.short.toInt() and 0xffff;val stop=data.short.toInt() and 0xffff
                            require(start>=uEnd && stop>start && stop<=columns);uEnd=stop
                            val style=data.get().toInt() and 0xff;require(style in 1..5) {"Invalid underline style"}
                            UnderlineRange(start,stop,style,data.int)
                        }
                        if(ranges.isEmpty()) linked else {
                            var uIndex=0
                            linked.map {cell->
                                while(uIndex<ranges.size && ranges[uIndex].end<=cell.x) uIndex++
                                val range=ranges.getOrNull(uIndex)
                                if(range!=null && cell.x>=range.start && cell.x<range.end)
                                    cell.copy(underlineStyle=range.style,underlineColor=range.color)
                                else cell
                            }
                        }
                    } else linked
                }
                val changed=data.short.toInt() and 0xffff;require(changed<=rows)
                val sameGrid=flag==2 && shift==0 && changed==0
                val lines: List<List<TerminalCell>>
                if(sameGrid) {
                    lines=previous!!.lines
                } else {
                    val mutableLines=if(flag==2) shifted(previous!!.lines,shift) else MutableList<List<TerminalCell>>(rows){emptyList()}
                    val seen=HashSet<Int>()
                    repeat(changed) {
                        val row=data.short.toInt() and 0xffff;require(row<rows && seen.add(row))
                        mutableLines[row]=readRow(row)
                    }
                    if(flag==2 && shift!=0) {
                        // Rows uncovered by the shift must be among the changed rows.
                        val uncovered=if(shift>0) (rows-shift until rows) else (0 until -shift)
                        require(uncovered.all {it in seen}) {"Missing rows after terminal shift"}
                    }
                    if(flag==3) require(changed==rows)
                    lines=mutableLines
                }
                var above=emptyList<List<TerminalCell>>();var below=emptyList<List<TerminalCell>>()
                if(version>=0x35545852) {
                    fun overscan(old: List<List<TerminalCell>>?,row: Int): List<List<TerminalCell>> {
                        val count=data.get().toInt() and 0xff
                        if(count==255) {require(flag==2 && old!=null) {"Missing overscan delta base"};return old}
                        require(count<=16)
                        return List(count) {readRow(row)}
                    }
                    above=overscan(previous?.above,-1);below=overscan(previous?.below,rows)
                }
                var cw=8;var ch=16;var placements=emptyList<TerminalImagePlacement>()
                if(version>=0x34545852) {
                    cw=data.int;ch=data.int;require(cw>0 && ch>0)
                    val images=if(flag==2) previous!!.images.associate {Pair(it.image.id,it.image.generation) to it.image}.toMutableMap() else mutableMapOf()
                    val assets=data.short.toInt() and 0xffff;require(assets<=4096)
                    val newKeys=HashSet<Pair<Long,Long>>()
                    var total=0L
                    repeat(assets) {
                        val id=data.int.toLong() and 0xffffffffL;val generation=data.long
                        val w=data.int;val h=data.int
                        val opaque=if(version>=0x39545852) {
                            val imageFlags=data.get().toInt() and 0xff
                            require(imageFlags<=1) {"Invalid terminal image flags"}
                            (imageFlags and 1)!=0
                        } else null
                        val n=data.int
                        require(w in 1..8192 && h in 1..8192 && n.toLong()==w.toLong()*h*4 && n<=data.remaining())
                        total+=n;require(total<=64*1024*1024)
                        val key=Pair(id,generation);require(newKeys.add(key))
                        images[key]=imageDecoder(id,generation,w,h,data,opaque)
                        data.position(data.position()+n)
                    }
                    val count=data.short.toInt() and 0xffff;require(count<=4096)
                    placements=List(count) {
                        val id=data.int.toLong() and 0xffffffffL;val generation=data.long
                        val image=images[Pair(id,generation)] ?: error("Missing terminal image pixels")
                        val layer=data.get().toInt() and 0xff;val z=data.int;val col=data.int;val row=data.int
                        val ox=data.int;val oy=data.int;val w=data.int;val h=data.int
                        val sx=data.int;val sy=data.int;val sw=data.int;val sh=data.int
                        require(layer in 0..2 && ox>=0 && oy>=0 && w>0 && h>0 && sx>=0 && sy>=0 && sw>0 && sh>0)
                        require(sx.toLong()+sw<=image.width && sy.toLong()+sh<=image.height)
                        TerminalImagePlacement(image,layer,z,col,row,ox,oy,w,h,sx,sy,sw,sh)
                    }.sortedWith(compareBy({it.layer},{it.z}))
                }
                var anchorX: Int?=null;var anchorY: Int?=null
                if(version>=0x37545852) {
                    val ax=data.int;val ay=data.int
                    require((ax==-1 && ay==-1) || (ax in 0 until columns && ay in 0 until rows)) {"Invalid cursor anchor"}
                    anchorX=ax.takeIf {it>=0};anchorY=ay.takeIf {it>=0}
                }
                val flatCells=if(sameGrid) previous!!.cells else lines.flatten()
                TerminalScreen(columns,rows,x.takeIf {it>=0},y.takeIf {it>=0},fg,bg,flatCells,scroll,lines,inputFlags,placements,cw,ch,above,below,cursorFlags and 3,cursorFlags and 4!=0,anchorX,anchorY)
            }
            else->error("Invalid terminal frame flag $flag")
        }
        val mainFrameUnchanged=data.get(data.position())==0.toByte()
        val previousMain=state.screen
        val frame=readFrame(previousMain)
        val previews=if(version>=0x34545852) {
            val count=data.short.toInt() and 0xffff;require(count<=32)
            buildMap(count) {
                repeat(count) {
                    val id=text()
                    require(id.isNotEmpty() && !containsKey(id))
                    val previous=if(version>=0x38545852) paneFrames[id] else null
                    put(id,readFrame(previous) ?: error("Missing preview frame"))
                }
            }
        } else emptyMap()
        require(!data.hasRemaining()) {"Trailing terminal packet data"}
        val paneFramesOnly=metadata.isEmpty() && mainFrameUnchanged && previews.isNotEmpty()
        val screenOnly=metadata.isEmpty() && !mainFrameUnchanged && frame!=null && previews.isEmpty()
        if(!paneFramesOnly) {
            val next=if(metadata.isNotEmpty()) AppState.parse(metadata,state.activity) else state
            state=next.copy(revision=nextRevision,screen=frame,previewFrames=previews)
        }
        if(version>=0x38545852) for((id,screen) in previews) {
            paneFrames.remove(id)
            paneFrames[id]=screen
            if(paneFrames.size>16) paneFrames.remove(paneFrames.keys.first())
        }
        if(bitmapPool!=null && !paneFramesOnly && previousMain!=null && previousMain!==frame && previousMain.images.isNotEmpty()) {
            val live=HashSet<TerminalImage>()
            frame?.images?.forEach {live.add(it.image)}
            paneFrames.values.forEach {pane->pane.images.forEach {live.add(it.image)}}
            previews.values.forEach {pane->pane.images.forEach {live.add(it.image)}}
            val retired=HashSet<TerminalImage>()
            for(p in previousMain.images) {
                val img=p.image
                val bmp=img.bitmap ?: continue
                if(img !in live && retired.add(img)) bitmapPool.retire(img,bmp,nextRevision)
            }
        }
        revision=nextRevision
        return when {
            paneFramesOnly -> TerminalUpdate.PaneFrames(previews)
            screenOnly -> TerminalUpdate.ScreenOnly(nextRevision,frame!!)
            else -> TerminalUpdate.Full(state)
        }
    }
    /** Move rows by [shift] (positive: content moved up), re-tagging each cell's row. */
    private fun shifted(lines: List<List<TerminalCell>>,shift: Int): MutableList<List<TerminalCell>> {
        if(shift==0) return lines.toMutableList()
        return MutableList(lines.size) {y->
            val from=y+shift
            if(from in lines.indices) lines[from].let {row->if(row.isEmpty() || row[0].y==y) row else row.map {it.copy(y=y)}} else emptyList()
        }
    }
}
