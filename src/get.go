package main

import (
	"fmt"
	"io"
	"log"
	"mime"
	"net/http"
	"os"
	"time"
)

func GetFilename(res *http.Response) string {
	var filename string
	contentDisposition := res.Header.Get("Content-Disposition")
	if contentDisposition != "" {
		disposition, params, err := mime.ParseMediaType(contentDisposition)
		fmt.Println("DISP: ", disposition)
		if err != nil {
			log.Fatal(err)
		}
		filename = params["filename"]
	} else {
		t := time.Now()
		formatted_time := t.Format("2006-01-02")
		filename = "download" + "-" + formatted_time
	}
	return filename
}

func printHeaders(res *http.Response) {
	// print headers (debug)
	fmt.Println("HEADERS:")
	res.Header.Write(os.Stdout)
}

func main() {
	var urlarg string
	if len(os.Args) < 2 {
		fmt.Println("Usage: ndownloader <url>")
		os.Exit(1)
	}
	urlarg = os.Args[1]

	fmt.Println()

	client := &http.Client{
		Transport:     &http.Transport{},
		CheckRedirect: nil,
	}
	res, err := client.Get(urlarg)
	if err != nil {
		log.Fatal(err)
	}

	// defer closing of the body field
	defer res.Body.Close()

	// get filename
	filename := GetFilename(res)
	fmt.Println("Starting download of file: ", filename)

	printHeaders(res)

	// 200 codes are fine
	// for > 299
	if res.StatusCode > 299 {
		body, _ := io.ReadAll(res.Body)
		log.Fatalf("GET failed with status code -- %d -- and \n body -- %s\n",
			res.StatusCode, body)
	}

	// create the file and defer its closing
	f, err := os.Create(filename)
	if err != nil {
		log.Fatal(err)
	}
	defer f.Close()

	// stream the data
	written, err := io.Copy(f, res.Body)
	if err != nil {
		log.Fatal(err)
	}

	fmt.Println("\n\ndownload job finished")
	fmt.Printf("response type: %s\n", res.Header.Get("Content-Type"))
	fmt.Printf("wrote %d bytes!\n", written)
}
