// Render with the pinned Poppler CLI defaults, keeping the PDF open in page mode.
#include <charconv>
#include <cmath>
#include <cstdio>
#include <memory>
#include <string_view>
#include <utility>

#include <GlobalParams.h>
#include <PDFDoc.h>
#include <SplashOutputDev.h>
#include <splash/SplashBitmap.h>
#include <splash/SplashErrorCodes.h>

static bool draw(PDFDoc &document, SplashOutputDev &output, int page)
{
    if (page < 1 || page > document.getNumPages())
        return false;
    constexpr double dpi = 96;
    double width = std::ceil(document.getPageMediaWidth(page) * dpi / 72);
    double height = std::ceil(document.getPageMediaHeight(page) * dpi / 72);
    int rotation = document.getPageRotate(page);
    if (rotation == 90 || rotation == 270)
        std::swap(width, height);
    if (!(width > 0 && width <= 4096 && height > 0 && height <= 4096 && width * height <= 3000000))
        return false;

    document.displayPageSlice(&output, page, dpi, dpi, 0, true, false, false,
                              0, 0, static_cast<int>(width), static_cast<int>(height));
    auto *bitmap = output.getBitmap();
    return bitmap && bitmap->getWidth() == width && bitmap->getHeight() == height;
}

static bool send_page(SplashBitmap &bitmap, int page)
{
    const auto row_bytes = static_cast<std::size_t>(bitmap.getWidth()) * 3;
    const auto height = bitmap.getHeight();
    char header[64];
    int header_len = std::snprintf(header, sizeof(header), "%d\nP6\n%d %d\n255\n",
                                   page, bitmap.getWidth(), height);
    if (header_len <= 0 || static_cast<std::size_t>(header_len) >= sizeof(header))
        return false;
    std::size_t length = static_cast<std::size_t>(header_len) + row_bytes * height;
    if (std::fprintf(stdout, "%012zu", length) < 0 ||
        std::fwrite(header, 1, header_len, stdout) != static_cast<std::size_t>(header_len))
        return false;
    const auto *pixels = bitmap.getDataPtr();
    for (int row = 0; row < height; ++row) {
        if (std::fwrite(pixels + row * bitmap.getRowSize(), 1, row_bytes, stdout) != row_bytes)
            return false;
    }
    return std::fflush(stdout) == 0;
}

int main(int argc, char **argv)
{
    if (argc == 2 && std::string_view(argv[1]) == "--supports-pages")
        return 0;
    const bool resident = argc == 3 && std::string_view(argv[2]) == "--pages";
    if (argc != 2 && !resident)
        return 2;
    globalParams = std::make_unique<GlobalParams>();
    PDFDoc document(std::make_unique<GooString>(argv[1]));
    if (!document.isOk() || document.getNumPages() < 1)
        return 1;

    SplashColor white = { 255, 255, 255 };
    SplashOutputDev output(splashModeRGB8, 4, false, white);
    output.setFontAntialias(true);
    output.setVectorAntialias(true);
    output.setEnableFreeType(true);
    output.startDoc(&document);
    if (!resident) {
        if (!draw(document, output, 1) || std::fputs("1\n", stdout) == EOF ||
            output.getBitmap()->writePNMFile(stdout) != splashOk || std::fflush(stdout) != 0)
            return 1;
        return 0;
    }

    char line[16];
    while (std::fgets(line, sizeof(line), stdin)) {
        const auto text = std::string_view(line);
        if (text.empty() || text.back() != '\n')
            return 2;
        const char *end = text.data() + text.size() - 1;
        int page = 0;
        auto parsed = std::from_chars(text.data(), end, page);
        if (parsed.ec != std::errc() || parsed.ptr != end)
            return 2;
        if (!draw(document, output, page)) {
            if (std::fputs("000000000000", stdout) == EOF || std::fflush(stdout) != 0)
                return 1;
        } else if (!send_page(*output.getBitmap(), page)) {
            return 1;
        }
    }
    return 0;
}
