//! Render PDF pages as JPEGs for models with image input.
use super::{Failure, Outcome, Part, PdfDetail, image, text};
use hayro::{
    PixmapSettings, RenderCache, RenderSettings,
    hayro_interpret::InterpreterSettings,
    hayro_syntax::{Pdf, page::Page},
    vello_cpu::color::palette::css::WHITE,
};
use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
pub(super) fn render(bytes: Vec<u8>, detail: Option<PdfDetail>) -> Outcome<Vec<Part>> {
    let extracted = lopdf::Document::load_mem(&bytes).ok();

    let pdf = Pdf::new(bytes).map_err(|_| Failure::document())?;
    let pages = pdf.pages();
    // Pages render independently. Keep rendering parallelism bounded.
    let workers = std::thread::available_parallelism()
        .map_or(1, |count| count.get())
        .clamp(1, 4)
        .min(pages.len().max(1));
    let encoded: Vec<Outcome<Vec<u8>>> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..workers)
            .map(|worker| {
                scope.spawn(move || {
                    let cache = RenderCache::new();
                    let interpreter = InterpreterSettings::default();
                    let settings = RenderSettings::default();
                    pages
                        .iter()
                        .skip(worker)
                        .step_by(workers)
                        .map(|page| encode(page, &cache, &interpreter, &settings))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut rendered: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap_or_default().into_iter())
            .collect();
        (0..pages.len())
            .map(|index| {
                rendered[index % workers]
                    .next()
                    .unwrap_or_else(|| Err(Failure::document()))
            })
            .collect()
    });
    let mut parts = Vec::new();
    for (index, jpeg) in encoded.into_iter().enumerate() {
        if let Some(document) = &extracted
            && let Ok(page_text) = document.extract_text(&[(index + 1) as u32])
            && !page_text.trim().is_empty()
        {
            parts.push(text(page_text));
        }
        parts.push(image("image/jpeg", &jpeg?, detail));
    }
    if parts.is_empty() {
        return Err(Failure::document());
    }
    Ok(parts)
}
fn encode<'a>(
    page: &'a Page<'a>,
    cache: &RenderCache<'a>,
    interpreter: &InterpreterSettings,
    settings: &RenderSettings,
) -> Outcome<Vec<u8>> {
    let (width, height) = page.render_dimensions();
    let scale = (1600.0 / width.max(height)).min(2.0);
    if !width.is_finite() || !height.is_finite() || width * scale < 1.0 || height * scale < 1.0 {
        return Err(Failure::document());
    }
    let bitmap = hayro::render(
        page,
        cache,
        interpreter,
        settings,
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    );
    let rgb: Vec<u8> = bitmap
        .data_as_u8_slice()
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
        .collect();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 82)
        .encode(
            &rgb,
            u32::from(bitmap.width()),
            u32::from(bitmap.height()),
            ExtendedColorType::Rgb8,
        )
        .map_err(|_| Failure::document())?;
    Ok(jpeg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{Document, Object, Stream, dictionary};

    #[test]
    fn a_pdf_with_twenty_one_pages_sends_each_page_and_its_text() -> anyhow::Result<()> {
        let mut document = Document::with_version("1.5");
        let pages = document.new_object_id();
        let font = document.add_object(
            dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" },
        );
        let mut kids = Vec::new();
        for number in 1..=21 {
            let instructions = format!("BT /F1 9 Tf 5 15 Td (PAGE{number}) Tj ET");
            let contents =
                document.add_object(Stream::new(dictionary! {}, instructions.into_bytes()));
            let page = document.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages,
                "Contents" => contents,
                "MediaBox" => vec![Object::Integer(0), Object::Integer(0), Object::Integer(160), Object::Integer(40)],
                "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
            });
            kids.push(Object::Reference(page));
        }
        document.objects.insert(
            pages,
            dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => 21 }.into(),
        );
        let catalog = document.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        document.trailer.set("Root", catalog);
        let mut encoded = Vec::new();
        document.save_to(&mut encoded)?;

        let parts = render(encoded, Some(PdfDetail::High)).unwrap();
        assert_eq!(parts.len(), 42);
        for (index, pair) in parts.as_chunks::<2>().0.iter().enumerate() {
            assert!(
                matches!(&pair[0], Part::Text { text, .. } if text.trim() == format!("PAGE{}", index + 1))
            );
            assert!(
                matches!(&pair[1], Part::ImageUrl { image_url, .. } if image_url.detail.as_deref() == Some("high"))
            );
        }
        Ok(())
    }
}
